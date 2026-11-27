//! MOAVI: device redirection (RDPDR, MS-RDPEFS) for web viewers.
//!
//! The web viewer shares a folder of its own PC (the browser's File System Access API) and the
//! target sees it as a redirected drive. The target's drive IRPs arrive here, are turned into
//! simple file operations ([`DriveOp`]) that the viewer performs on its folder, and the
//! answers ([`DriveReply`]) are turned back into IRP completions.
//!
//! The RDPDR channel processor is synchronous; [`WebRdpdrBackend`] only queues what arrives
//! and the client's active loop hands every IRP to [`DriveFs::handle`] on a task of its own.
//! The completions come back to the active loop, which frames and sends them.
//!
//! Written against MS-RDPEFS and MS-FSCC (no third-party drive code).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bytes::Bytes;
use ironrdp::core::impl_as_any;
use ironrdp::pdu::PduResult;
use ironrdp::rdpdr::RdpdrBackend;
use ironrdp::rdpdr::pdu::RdpdrPdu;
use ironrdp::rdpdr::pdu::efs::{
    Boolean, Characteristics, ClientDriveQueryDirectoryResponse,
    ClientDriveQueryInformationResponse, ClientDriveQueryVolumeInformationResponse,
    ClientDriveSetInformationResponse, CreateDisposition, CreateOptions, DesiredAccess,
    DeviceCloseResponse, DeviceControlRequest, DeviceControlResponse, DeviceCreateRequest,
    DeviceCreateResponse, DeviceIoRequest, DeviceIoResponse, DeviceReadResponse,
    DeviceWriteResponse, FileAttributeTagInformation, FileAttributes, FileBasicInformation,
    FileBothDirectoryInformation, FileDirectoryInformation, FileFsAttributeInformation,
    FileFsDeviceInformation, FileFsFullSizeInformation, FileFsSizeInformation,
    FileFsVolumeInformation, FileFullDirectoryInformation, FileInformationClass,
    FileInformationClassLevel, FileNamesInformation, FileStandardInformation,
    FileSystemAttributes, FileSystemInformationClass, FileSystemInformationClassLevel,
    Information, NtStatus, PrinterIoRequest, ServerDeviceAnnounceResponse, ServerDriveIoRequest,
    ServerDriveQueryDirectoryRequest, ServerDriveSetInformationRequest,
};
use ironrdp::rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp::svc::SvcMessage;
use tokio::sync::mpsc::{Sender, UnboundedSender};
use tokio::sync::{Mutex, oneshot};
use tracing::{debug, info, warn};
use warpgate_common::WebClipboardMode;
use warpgate_core::{DesktopEvent, DriveEntry, DriveError, DriveOp, DriveReply};

/// The shared folder's RDPDR device id.
pub(crate) const DRIVE_DEVICE_ID: u32 = 1;
/// The virtual printer's RDPDR device id.
pub(crate) const PRINTER_DEVICE_ID: u32 = 2;
/// "<drive> on <this>" in the target's File Explorer.
pub(crate) const COMPUTER_NAME: &str = "MOAVI";

/// How long the viewer may take for one file operation.
const VIEWER_TIMEOUT: Duration = Duration::from_secs(30);
/// The most the target may read in one request (it asks for 64 KiB at a time in practice).
const MAX_READ: u32 = 4 * 1024 * 1024;

// NTSTATUS values ironrdp-rdpdr has no constant for (MS-ERREF 2.3.1).
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
const STATUS_OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
const STATUS_OBJECT_NAME_INVALID: u32 = 0xC000_0033;
const STATUS_IO_TIMEOUT: u32 = 0xC000_00B5;
const STATUS_DEVICE_NOT_CONNECTED: u32 = 0xC000_009D;

/// What the RDPDR channel processor hands the active loop.
#[derive(Debug)]
pub(crate) enum RdpdrOut {
    /// The target logged the user on: post-logon devices (drives) may be announced now.
    LoggedOn,
    /// The target answered a device announce.
    Announced { device_id: u32, ok: bool },
    /// A drive IRP, for [`DriveFs::handle`].
    Drive(ServerDriveIoRequest),
    /// A printer IRP, for [`crate::printer::PrintJobs`].
    Printer(PrinterIoRequest),
    /// A drive IRP's completion, from the task that handled it.
    Done(Vec<SvcMessage>),
}

/// The RDPDR backend: queues what arrives for the active loop, answers nothing itself.
#[derive(Debug)]
pub(crate) struct WebRdpdrBackend {
    tx: UnboundedSender<RdpdrOut>,
}

impl WebRdpdrBackend {
    pub(crate) const fn new(tx: UnboundedSender<RdpdrOut>) -> Self {
        Self { tx }
    }
}

impl_as_any!(WebRdpdrBackend);

impl RdpdrBackend for WebRdpdrBackend {
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        let _ = self.tx.send(RdpdrOut::Announced {
            device_id: pdu.device_id,
            ok: pdu.result_code == NtStatus::SUCCESS,
        });
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<()> {
        // No smart card is announced.
        Ok(())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let _ = self.tx.send(RdpdrOut::Drive(req));
        Ok(Vec::new())
    }

    fn handle_user_logged_on(
        &mut self,
        _rdpdr: &mut ironrdp::rdpdr::Rdpdr,
    ) -> PduResult<Vec<SvcMessage>> {
        let _ = self.tx.send(RdpdrOut::LoggedOn);
        Ok(Vec::new())
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        let _ = self.tx.send(RdpdrOut::Printer(req));
        Ok(Vec::new())
    }
}

/// A drive name the target accepts: ASCII letters, digits, `-` and `_` (the DOS name is cut
/// to 7 ASCII chars; anything else would not survive), "PC" when nothing is left.
pub(crate) fn drive_name(requested: &str) -> String {
    let name: String = requested
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    if name.is_empty() {
        "PC".to_owned()
    } else {
        name
    }
}

/// An RDP path (`\dir\file`) as a [`DriveOp`] path (`dir/file`); None for `.` / `..`
/// components or characters a file name cannot have.
pub(crate) fn rdp_path(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split(['\\', '/']) {
        match part {
            "" => {}
            "." | ".." => return None,
            p if p.chars().any(|c| matches!(c, ':' | '<' | '>' | '"' | '|' | '\0')) => {
                return None;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Case-insensitive `*` / `?` match of a directory query pattern.
pub(crate) fn wildcard_match(pattern: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', rest)) => (0..=n.len()).any(|i| go(rest, &n[i..])),
            Some(('?', rest)) => !n.is_empty() && go(rest, &n[1..]),
            Some((c, rest)) => n
                .split_first()
                .is_some_and(|(h, t)| h.to_lowercase().eq(c.to_lowercase()) && go(rest, t)),
        }
    }
    // "*.*" means everything, as on Windows
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    go(&p, &n)
}

/// Unix milliseconds as a Windows FILETIME (100 ns since 1601-01-01).
pub(crate) const fn filetime(ms: i64) -> i64 {
    (ms + 11_644_473_600_000) * 10_000
}

fn status_of(error: DriveError) -> NtStatus {
    NtStatus::from(match error {
        DriveError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        DriveError::Exists => u32::from(NtStatus::OBJECT_NAME_COLLISION),
        DriveError::NotEmpty => u32::from(NtStatus::DIRECTORY_NOT_EMPTY),
        DriveError::NotDirectory => u32::from(NtStatus::NOT_A_DIRECTORY),
        DriveError::IsDirectory => STATUS_FILE_IS_A_DIRECTORY,
        DriveError::Denied => u32::from(NtStatus::ACCESS_DENIED),
        DriveError::Io => u32::from(NtStatus::UNSUCCESSFUL),
    })
}

/// Why a file operation did not give an answer.
#[derive(Debug, Clone, Copy)]
enum Failed {
    Viewer(DriveError),
    Timeout,
    Gone,
}

impl Failed {
    fn status(self) -> NtStatus {
        match self {
            Self::Viewer(e) => status_of(e),
            Self::Timeout => NtStatus::from(STATUS_IO_TIMEOUT),
            Self::Gone => NtStatus::from(STATUS_DEVICE_NOT_CONNECTED),
        }
    }
}

#[derive(Debug)]
struct OpenFile {
    path: String,
    delete_on_close: bool,
    /// The query-directory listing being walked and the next entry.
    listing: Option<(Vec<DriveEntry>, usize)>,
    read: u64,
    written: u64,
}

#[derive(Debug, Default)]
struct Files {
    open: HashMap<u32, OpenFile>,
    next_id: u32,
}

/// The shared folder as the target sees it: the open handles and the calls to the viewer.
#[derive(Debug)]
pub(crate) struct DriveFs {
    mode: WebClipboardMode,
    events: Sender<DesktopEvent>,
    next_call: AtomicU32,
    calls: Mutex<HashMap<u32, oneshot::Sender<DriveReply>>>,
    files: Mutex<Files>,
    label: std::sync::Mutex<String>,
}

type Completion = Vec<SvcMessage>;

fn msg(pdu: RdpdrPdu) -> Completion {
    vec![SvcMessage::from(pdu)]
}

impl DriveFs {
    pub(crate) fn new(mode: WebClipboardMode, events: Sender<DesktopEvent>) -> Arc<Self> {
        Arc::new(Self {
            mode,
            events,
            next_call: AtomicU32::new(1),
            calls: Mutex::new(HashMap::new()),
            files: Mutex::new(Files {
                open: HashMap::new(),
                next_id: 1,
            }),
            label: std::sync::Mutex::new(String::new()),
        })
    }

    pub(crate) const fn mode(&self) -> WebClipboardMode {
        self.mode
    }

    /// A new share: forget the handles of the previous one, fail its pending calls.
    pub(crate) async fn reset(&self, label: &str) {
        if let Ok(mut l) = self.label.lock() {
            label.clone_into(&mut l);
        }
        self.files.lock().await.open.clear();
        self.calls.lock().await.clear();
    }

    /// The viewer's answer to `call`.
    pub(crate) async fn reply(&self, call: u32, reply: DriveReply) {
        if let Some(tx) = self.calls.lock().await.remove(&call) {
            let _ = tx.send(reply);
        }
    }

    async fn ask(&self, op: DriveOp) -> Result<DriveReply, Failed> {
        let call = self.next_call.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.calls.lock().await.insert(call, tx);
        if self
            .events
            .send(DesktopEvent::DriveRequest { call, op })
            .await
            .is_err()
        {
            self.calls.lock().await.remove(&call);
            return Err(Failed::Gone);
        }
        match tokio::time::timeout(VIEWER_TIMEOUT, rx).await {
            Ok(Ok(reply)) => match reply.error {
                Some(e) => Err(Failed::Viewer(e)),
                None => Ok(reply),
            },
            Ok(Err(_)) => Err(Failed::Gone),
            Err(_) => {
                self.calls.lock().await.remove(&call);
                Err(Failed::Timeout)
            }
        }
    }

    async fn stat(&self, path: &str) -> Result<DriveEntry, Failed> {
        let reply = self
            .ask(DriveOp::Stat {
                path: path.to_owned(),
            })
            .await?;
        reply.stat.ok_or(Failed::Viewer(DriveError::Io))
    }

    async fn list(&self, path: &str) -> Result<Vec<DriveEntry>, Failed> {
        let reply = self
            .ask(DriveOp::List {
                path: path.to_owned(),
            })
            .await?;
        Ok(reply.entries.unwrap_or_default())
    }

    /// Complete one drive IRP.
    pub(crate) async fn handle(&self, req: ServerDriveIoRequest) -> Completion {
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(r) => self.create(r).await,
            ServerDriveIoRequest::DeviceCloseRequest(r) => self.close(r.device_io_request).await,
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(r) => {
                self.query_information(r.device_io_request, r.file_info_class_lvl)
                    .await
            }
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => {
                self.query_directory(r).await
            }
            // Never completed: change notifications are not watched (the target re-lists).
            ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(_) => Vec::new(),
            ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(r) => {
                self.query_volume(r.device_io_request, r.fs_info_class_lvl)
            }
            ServerDriveIoRequest::DeviceControlRequest(r) => msg(
                RdpdrPdu::DeviceControlResponse(DeviceControlResponse::new(
                    r,
                    NtStatus::SUCCESS,
                    None,
                )),
            ),
            ServerDriveIoRequest::DeviceReadRequest(r) => {
                self.read(r.device_io_request, r.offset, r.length).await
            }
            ServerDriveIoRequest::DeviceWriteRequest(r) => {
                self.write(r.device_io_request, r.offset, r.write_data).await
            }
            ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => {
                self.set_information(r).await
            }
            // DR_DRIVE_LOCK_RSP has the DR_CLOSE_RSP shape (IoCompletion + 5 bytes padding).
            ServerDriveIoRequest::ServerDriveLockControlRequest(r) => {
                msg(RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
                    device_io_response: DeviceIoResponse::new(
                        r.device_io_request,
                        NtStatus::SUCCESS,
                    ),
                }))
            }
        }
    }

    fn create_failed(io: DeviceIoRequest, status: NtStatus) -> Completion {
        msg(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            file_id: 0,
            information: Information::empty(),
        }))
    }

    async fn create(&self, req: DeviceCreateRequest) -> Completion {
        let io = req.device_io_request.clone();
        let Some(path) = rdp_path(&req.path) else {
            return Self::create_failed(io, NtStatus::from(STATUS_OBJECT_NAME_INVALID));
        };
        let want_dir = req
            .create_options
            .contains(CreateOptions::FILE_DIRECTORY_FILE);
        let want_file = req
            .create_options
            .contains(CreateOptions::FILE_NON_DIRECTORY_FILE);
        let delete_on_close = req
            .create_options
            .contains(CreateOptions::FILE_DELETE_ON_CLOSE);
        let writes = req.desired_access.intersects(
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
                | DesiredAccess::DELETE,
        ) || delete_on_close;
        let disposition = req.create_disposition;

        let existing = match self.stat(&path).await {
            Ok(e) => Some(e),
            Err(Failed::Viewer(DriveError::NotFound)) => None,
            Err(e) => return Self::create_failed(io, e.status()),
        };

        let information = match existing {
            Some(ref e) => {
                if disposition == CreateDisposition::FILE_CREATE {
                    return Self::create_failed(io, NtStatus::OBJECT_NAME_COLLISION);
                }
                if e.directory && want_file {
                    return Self::create_failed(io, NtStatus::from(STATUS_FILE_IS_A_DIRECTORY));
                }
                if !e.directory && want_dir {
                    return Self::create_failed(io, NtStatus::NOT_A_DIRECTORY);
                }
                if writes && !self.mode.allows_out() {
                    return Self::create_failed(io, NtStatus::ACCESS_DENIED);
                }
                let overwrite = !e.directory
                    && (disposition == CreateDisposition::FILE_SUPERSEDE
                        || disposition == CreateDisposition::FILE_OVERWRITE
                        || disposition == CreateDisposition::FILE_OVERWRITE_IF);
                if overwrite {
                    if !self.mode.allows_out() {
                        return Self::create_failed(io, NtStatus::ACCESS_DENIED);
                    }
                    if let Err(e) = self
                        .ask(DriveOp::Truncate {
                            path: path.clone(),
                            size: 0,
                        })
                        .await
                    {
                        return Self::create_failed(io, e.status());
                    }
                    Information::FILE_OVERWRITTEN
                } else {
                    Information::FILE_OPENED
                }
            }
            None => {
                if disposition == CreateDisposition::FILE_OPEN
                    || disposition == CreateDisposition::FILE_OVERWRITE
                {
                    // the folder it would be in is missing too?
                    let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
                    let status = if parent.is_empty() || self.stat(parent).await.is_ok() {
                        STATUS_OBJECT_NAME_NOT_FOUND
                    } else {
                        STATUS_OBJECT_PATH_NOT_FOUND
                    };
                    return Self::create_failed(io, NtStatus::from(status));
                }
                if !self.mode.allows_out() {
                    return Self::create_failed(io, NtStatus::ACCESS_DENIED);
                }
                if let Err(e) = self
                    .ask(DriveOp::Create {
                        path: path.clone(),
                        directory: want_dir,
                    })
                    .await
                {
                    return Self::create_failed(io, e.status());
                }
                info!(path = %path, directory = want_dir, "Drive: created");
                Information::FILE_SUPERSEDED
            }
        };

        let file_id = {
            let mut files = self.files.lock().await;
            let id = files.next_id;
            files.next_id = files.next_id.wrapping_add(1).max(1);
            files.open.insert(
                id,
                OpenFile {
                    path,
                    delete_on_close,
                    listing: None,
                    read: 0,
                    written: 0,
                },
            );
            id
        };
        msg(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(io, NtStatus::SUCCESS),
            file_id,
            information,
        }))
    }

    async fn close(&self, io: DeviceIoRequest) -> Completion {
        let file = self.files.lock().await.open.remove(&io.file_id);
        let mut status = NtStatus::SUCCESS;
        if let Some(file) = file {
            if file.read > 0 || file.written > 0 {
                info!(path = %file.path, read = file.read, written = file.written, "Drive: file transfer");
            }
            if file.delete_on_close {
                match self
                    .ask(DriveOp::Delete {
                        path: file.path.clone(),
                    })
                    .await
                {
                    Ok(_) => info!(path = %file.path, "Drive: deleted"),
                    Err(e) => status = e.status(),
                }
            }
        }
        msg(RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
            device_io_response: DeviceIoResponse::new(io, status),
        }))
    }

    async fn path_of(&self, file_id: u32) -> Option<(String, bool)> {
        self.files
            .lock()
            .await
            .open
            .get(&file_id)
            .map(|f| (f.path.clone(), f.delete_on_close))
    }

    fn attributes(&self, entry: &DriveEntry) -> FileAttributes {
        let mut attrs = if entry.directory {
            FileAttributes::FILE_ATTRIBUTE_DIRECTORY
        } else {
            FileAttributes::FILE_ATTRIBUTE_ARCHIVE
        };
        if !self.mode.allows_out() {
            attrs |= FileAttributes::FILE_ATTRIBUTE_READONLY;
        }
        attrs
    }

    async fn query_information(
        &self,
        io: DeviceIoRequest,
        class: FileInformationClassLevel,
    ) -> Completion {
        let fail = |io, status| {
            msg(RdpdrPdu::ClientDriveQueryInformationResponse(
                ClientDriveQueryInformationResponse {
                    device_io_response: DeviceIoResponse::new(io, status),
                    buffer: None,
                },
            ))
        };
        let Some((path, delete_pending)) = self.path_of(io.file_id).await else {
            return fail(io, NtStatus::UNSUCCESSFUL);
        };
        let entry = match self.stat(&path).await {
            Ok(e) => e,
            Err(e) => return fail(io, e.status()),
        };
        let t = filetime(entry.modified_ms);
        let size = i64::try_from(entry.size).unwrap_or(i64::MAX);
        let buffer = if class == FileInformationClassLevel::FILE_BASIC_INFORMATION {
            FileInformationClass::Basic(FileBasicInformation {
                creation_time: t,
                last_access_time: t,
                last_write_time: t,
                change_time: t,
                file_attributes: self.attributes(&entry),
            })
        } else if class == FileInformationClassLevel::FILE_STANDARD_INFORMATION {
            FileInformationClass::Standard(FileStandardInformation {
                allocation_size: size,
                end_of_file: size,
                number_of_links: 1,
                delete_pending: if delete_pending {
                    Boolean::True
                } else {
                    Boolean::False
                },
                directory: if entry.directory {
                    Boolean::True
                } else {
                    Boolean::False
                },
            })
        } else if class == FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION {
            FileInformationClass::AttributeTag(FileAttributeTagInformation {
                file_attributes: self.attributes(&entry),
                reparse_tag: 0,
            })
        } else {
            return fail(io, NtStatus::NOT_SUPPORTED);
        };
        msg(RdpdrPdu::ClientDriveQueryInformationResponse(
            ClientDriveQueryInformationResponse {
                device_io_response: DeviceIoResponse::new(io, NtStatus::SUCCESS),
                buffer: Some(buffer),
            },
        ))
    }

    fn directory_entry(
        &self,
        class: &FileInformationClassLevel,
        entry: &DriveEntry,
    ) -> Option<FileInformationClass> {
        let t = filetime(entry.modified_ms);
        let size = i64::try_from(entry.size).unwrap_or(i64::MAX);
        let attrs = self.attributes(entry);
        let name = entry.name.clone();
        Some(
            if *class == FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION {
                FileInformationClass::BothDirectory(FileBothDirectoryInformation::new(
                    t, t, t, t, size, attrs, name,
                ))
            } else if *class == FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION {
                FileInformationClass::FullDirectory(FileFullDirectoryInformation::new(
                    t, t, t, t, size, attrs, name,
                ))
            } else if *class == FileInformationClassLevel::FILE_DIRECTORY_INFORMATION {
                FileInformationClass::Directory(FileDirectoryInformation::new(
                    t, t, t, t, size, attrs, name,
                ))
            } else if *class == FileInformationClassLevel::FILE_NAMES_INFORMATION {
                FileInformationClass::Names(FileNamesInformation::new(name))
            } else {
                return None;
            },
        )
    }

    async fn query_directory(&self, req: ServerDriveQueryDirectoryRequest) -> Completion {
        let io = req.device_io_request.clone();
        let respond = |io, status, buffer| {
            msg(RdpdrPdu::ClientDriveQueryDirectoryResponse(
                ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(io, status),
                    buffer,
                },
            ))
        };
        let class = req.file_info_class_lvl.clone();
        if req.initial_query != 0 {
            // the path is "<folder>\<pattern>"
            let Some(full) = rdp_path(&req.path) else {
                return respond(io, NtStatus::from(STATUS_OBJECT_NAME_INVALID), None);
            };
            let (folder, pattern) = full.rsplit_once('/').unwrap_or(("", full.as_str()));
            let pattern = if pattern.is_empty() { "*" } else { pattern };
            let entries = if pattern.contains(['*', '?']) {
                match self.list(folder).await {
                    Ok(list) => list
                        .into_iter()
                        .filter(|e| wildcard_match(pattern, &e.name))
                        .collect::<Vec<_>>(),
                    Err(e) => return respond(io, e.status(), None),
                }
            } else {
                match self.stat(&full).await {
                    Ok(mut e) => {
                        pattern.clone_into(&mut e.name);
                        vec![e]
                    }
                    Err(Failed::Viewer(DriveError::NotFound)) => Vec::new(),
                    Err(e) => return respond(io, e.status(), None),
                }
            };
            let mut files = self.files.lock().await;
            let Some(file) = files.open.get_mut(&io.file_id) else {
                return respond(io, NtStatus::UNSUCCESSFUL, None);
            };
            file.listing = Some((entries, 0));
        }
        let next = {
            let mut files = self.files.lock().await;
            let Some(file) = files.open.get_mut(&io.file_id) else {
                return respond(io, NtStatus::UNSUCCESSFUL, None);
            };
            match file.listing.as_mut() {
                Some((entries, pos)) if *pos < entries.len() => {
                    let e = entries[*pos].clone();
                    *pos += 1;
                    Some(e)
                }
                _ => None,
            }
        };
        match next {
            Some(entry) => match self.directory_entry(&class, &entry) {
                Some(buffer) => respond(io, NtStatus::SUCCESS, Some(buffer)),
                None => respond(io, NtStatus::NOT_SUPPORTED, None),
            },
            None => respond(io, NtStatus::NO_MORE_FILES, None),
        }
    }

    fn query_volume(
        &self,
        io: DeviceIoRequest,
        class: FileSystemInformationClassLevel,
    ) -> Completion {
        // The viewer's disk size is not known to the browser; a large, mostly free volume.
        const UNITS: i64 = 256 * 1024 * 1024; // x 4 KiB = 1 TiB
        let label = self
            .label
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default();
        let buffer = if class == FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION {
            FileSystemInformationClass::FileFsVolumeInformation(FileFsVolumeInformation {
                volume_creation_time: 0,
                volume_serial_number: 0x4D4F_4156, // "MOAV"
                supports_objects: Boolean::False,
                volume_label: label,
            })
        } else if class == FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION {
            FileSystemInformationClass::FileFsSizeInformation(FileFsSizeInformation {
                total_alloc_units: UNITS,
                available_alloc_units: UNITS / 2,
                sectors_per_alloc_unit: 8,
                bytes_per_sector: 512,
            })
        } else if class == FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION {
            FileSystemInformationClass::FileFsFullSizeInformation(FileFsFullSizeInformation {
                total_alloc_units: UNITS,
                caller_available_alloc_units: UNITS / 2,
                actual_available_alloc_units: UNITS / 2,
                sectors_per_alloc_unit: 8,
                bytes_per_sector: 512,
            })
        } else if class == FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION {
            let mut attrs = FileSystemAttributes::FILE_CASE_PRESERVED_NAMES
                | FileSystemAttributes::FILE_UNICODE_ON_DISK;
            if !self.mode.allows_out() {
                attrs |= FileSystemAttributes::FILE_READ_ONLY_VOLUME;
            }
            FileSystemInformationClass::FileFsAttributeInformation(FileFsAttributeInformation {
                file_system_attributes: attrs,
                max_component_name_len: 255,
                file_system_name: "MOAVI".to_owned(),
            })
        } else if class == FileSystemInformationClassLevel::FILE_FS_DEVICE_INFORMATION {
            FileSystemInformationClass::FileFsDeviceInformation(FileFsDeviceInformation {
                device_type: 0x0000_0007, // FILE_DEVICE_DISK
                characteristics: Characteristics::FILE_REMOTE_DEVICE,
            })
        } else {
            return msg(RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                ClientDriveQueryVolumeInformationResponse::new(io, NtStatus::NOT_SUPPORTED, None),
            ));
        };
        msg(RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
            ClientDriveQueryVolumeInformationResponse::new(io, NtStatus::SUCCESS, Some(buffer)),
        ))
    }

    async fn read(&self, io: DeviceIoRequest, offset: u64, length: u32) -> Completion {
        let respond = |io, status, read_data| {
            msg(RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
                device_io_reply: DeviceIoResponse::new(io, status),
                read_data,
            }))
        };
        if !self.mode.allows_in() {
            return respond(io, NtStatus::ACCESS_DENIED, Vec::new());
        }
        let Some((path, _)) = self.path_of(io.file_id).await else {
            return respond(io, NtStatus::UNSUCCESSFUL, Vec::new());
        };
        match self
            .ask(DriveOp::Read {
                path,
                offset,
                length: length.min(MAX_READ),
            })
            .await
        {
            Ok(reply) => {
                let data = reply.data.map(|d: Bytes| d.to_vec()).unwrap_or_default();
                if let Some(f) = self.files.lock().await.open.get_mut(&io.file_id) {
                    f.read += data.len() as u64;
                }
                respond(io, NtStatus::SUCCESS, data)
            }
            Err(e) => respond(io, e.status(), Vec::new()),
        }
    }

    async fn write(&self, io: DeviceIoRequest, offset: u64, data: Vec<u8>) -> Completion {
        let respond = |io, status, length| {
            msg(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                device_io_reply: DeviceIoResponse::new(io, status),
                length,
            }))
        };
        if !self.mode.allows_out() {
            return respond(io, NtStatus::ACCESS_DENIED, 0);
        }
        let Some((path, _)) = self.path_of(io.file_id).await else {
            return respond(io, NtStatus::UNSUCCESSFUL, 0);
        };
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        match self
            .ask(DriveOp::Write {
                path,
                offset,
                data: Bytes::from(data),
            })
            .await
        {
            Ok(reply) => {
                let written = reply.written.unwrap_or(len);
                if let Some(f) = self.files.lock().await.open.get_mut(&io.file_id) {
                    f.written += u64::from(written);
                }
                respond(io, NtStatus::SUCCESS, written)
            }
            Err(e) => respond(io, e.status(), 0),
        }
    }

    async fn set_information(&self, req: ServerDriveSetInformationRequest) -> Completion {
        let status = self.set_information_status(&req).await;
        match ClientDriveSetInformationResponse::new(&req, status) {
            Ok(r) => msg(RdpdrPdu::ClientDriveSetInformationResponse(r)),
            Err(e) => {
                warn!(%e, "Drive: set-information response");
                Vec::new()
            }
        }
    }

    async fn set_information_status(&self, req: &ServerDriveSetInformationRequest) -> NtStatus {
        let file_id = req.device_io_request.file_id;
        let Some((path, _)) = self.path_of(file_id).await else {
            return NtStatus::UNSUCCESSFUL;
        };
        match &req.set_buffer {
            // times and attributes are not kept by the browser's file API
            FileInformationClass::Basic(_) => NtStatus::SUCCESS,
            FileInformationClass::Allocation(_) => NtStatus::SUCCESS,
            FileInformationClass::EndOfFile(info) => {
                if !self.mode.allows_out() {
                    return NtStatus::ACCESS_DENIED;
                }
                let size = u64::try_from(info.end_of_file).unwrap_or(0);
                match self.ask(DriveOp::Truncate { path, size }).await {
                    Ok(_) => NtStatus::SUCCESS,
                    Err(e) => e.status(),
                }
            }
            FileInformationClass::Disposition(info) => {
                if !self.mode.allows_out() {
                    return NtStatus::ACCESS_DENIED;
                }
                let delete = info.delete_pending != 0;
                if delete {
                    // a folder must be empty to be deleted
                    if let Ok(e) = self.stat(&path).await
                        && e.directory
                    {
                        match self.list(&path).await {
                            Ok(list) if !list.is_empty() => return NtStatus::DIRECTORY_NOT_EMPTY,
                            Err(e) => return e.status(),
                            Ok(_) => {}
                        }
                    }
                }
                if let Some(f) = self.files.lock().await.open.get_mut(&file_id) {
                    f.delete_on_close = delete;
                }
                NtStatus::SUCCESS
            }
            FileInformationClass::Rename(info) => {
                if !self.mode.allows_out() {
                    return NtStatus::ACCESS_DENIED;
                }
                let Some(to) = rdp_path(&info.file_name) else {
                    return NtStatus::from(STATUS_OBJECT_NAME_INVALID);
                };
                if matches!(info.replace_if_exists, Boolean::True)
                    && let Ok(existing) = self.stat(&to).await
                    && !existing.directory
                    && let Err(e) = self.ask(DriveOp::Delete { path: to.clone() }).await
                {
                    return e.status();
                }
                match self
                    .ask(DriveOp::Rename {
                        from: path.clone(),
                        to: to.clone(),
                    })
                    .await
                {
                    Ok(_) => {
                        info!(from = %path, to = %to, "Drive: renamed");
                        if let Some(f) = self.files.lock().await.open.get_mut(&file_id) {
                            f.path = to;
                        }
                        NtStatus::SUCCESS
                    }
                    Err(e) => e.status(),
                }
            }
            other => {
                debug!(?other, "Drive: set-information class not supported");
                NtStatus::NOT_SUPPORTED
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdp_paths_become_relative_and_refuse_escapes() {
        assert_eq!(rdp_path("\\").as_deref(), Some(""));
        assert_eq!(rdp_path("\\a\\b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(rdp_path("a\\\\b").as_deref(), Some("a/b"));
        assert_eq!(rdp_path("\\a\\..\\b"), None);
        assert_eq!(rdp_path("\\a\\.\\b"), None);
        assert_eq!(rdp_path("\\c:\\x"), None);
    }

    #[test]
    fn wildcards_match_like_windows() {
        assert!(wildcard_match("*", "abc"));
        assert!(wildcard_match("*.*", "abc"));
        assert!(wildcard_match("*.TXT", "notes.txt"));
        assert!(wildcard_match("a?c", "ABC"));
        assert!(!wildcard_match("*.txt", "notes.doc"));
    }

    #[test]
    fn drive_names_are_ascii() {
        assert_eq!(drive_name("문서"), "PC");
        assert_eq!(drive_name("My Files"), "MyFiles");
        assert_eq!(drive_name("D"), "D");
    }

    #[test]
    fn filetime_epoch() {
        assert_eq!(filetime(0), 116_444_736_000_000_000);
    }
}
