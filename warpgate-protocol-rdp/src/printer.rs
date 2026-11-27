//! MOAVI: the web viewer's virtual printer (RDPDR printer device, MS-RDPEPC).
//!
//! The target prints through the "MS Publisher Imagesetter" PostScript driver; the job's
//! bytes are gathered here, turned into a PDF with Ghostscript (`gs`, in the image) and
//! handed to the viewer as [`warpgate_core::DesktopEvent::PrintJob`].

use std::collections::HashMap;
use std::process::Stdio;

use bytes::Bytes;
use ironrdp::rdpdr::pdu::RdpdrPdu;
use ironrdp::rdpdr::pdu::efs::{
    DeviceCloseResponse, DeviceCreateResponse, DeviceIoResponse, DeviceWriteResponse,
    Information, NtStatus, PrinterIoRequest,
};
use ironrdp::svc::SvcMessage;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

/// The printer's name in the target.
pub(crate) const PRINTER_NAME: &str = "MOAVI PDF";
/// The largest job kept; a bigger one is refused.
const MAX_JOB_BYTES: usize = 128 * 1024 * 1024;

/// A finished print job, for the viewer.
#[derive(Debug)]
pub(crate) struct FinishedJob {
    pub name: String,
    pub postscript: Vec<u8>,
}

/// The print jobs open on the virtual printer.
#[derive(Debug, Default)]
pub(crate) struct PrintJobs {
    jobs: HashMap<u32, Vec<u8>>,
    next_id: u32,
    too_big: HashMap<u32, bool>,
}

impl PrintJobs {
    /// Answer one printer IRP; a closed job comes back for conversion.
    pub(crate) fn handle(&mut self, req: PrinterIoRequest) -> (Vec<SvcMessage>, Option<FinishedJob>) {
        match req {
            PrinterIoRequest::Create(r) => {
                self.next_id = self.next_id.wrapping_add(1).max(1);
                let id = self.next_id;
                self.jobs.insert(id, Vec::new());
                (
                    vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                        device_io_reply: DeviceIoResponse::new(r.device_io_request, NtStatus::SUCCESS),
                        file_id: id,
                        information: Information::FILE_OPENED,
                    }))],
                    None,
                )
            }
            PrinterIoRequest::Write(r) => {
                let id = r.device_io_request.file_id;
                let length = u32::try_from(r.write_data.len()).unwrap_or(u32::MAX);
                let status = match self.jobs.get_mut(&id) {
                    Some(job) if job.len() + r.write_data.len() <= MAX_JOB_BYTES => {
                        job.extend_from_slice(&r.write_data);
                        NtStatus::SUCCESS
                    }
                    Some(job) => {
                        job.clear();
                        self.too_big.insert(id, true);
                        NtStatus::from(0xC000_007F) // STATUS_DISK_FULL
                    }
                    None => NtStatus::UNSUCCESSFUL,
                };
                (
                    vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                        device_io_reply: DeviceIoResponse::new(r.device_io_request, status),
                        length: if status == NtStatus::SUCCESS { length } else { 0 },
                    }))],
                    None,
                )
            }
            PrinterIoRequest::Close(r) => {
                let id = r.device_io_request.file_id;
                let job = self.jobs.remove(&id);
                let too_big = self.too_big.remove(&id).unwrap_or(false);
                let reply = vec![SvcMessage::from(RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
                    device_io_response: DeviceIoResponse::new(r.device_io_request, NtStatus::SUCCESS),
                }))];
                let finished = match job {
                    Some(postscript) if !postscript.is_empty() && !too_big => Some(FinishedJob {
                        name: job_title(&postscript),
                        postscript,
                    }),
                    _ => {
                        if too_big {
                            warn!(limit = MAX_JOB_BYTES, "Print job too large, dropped");
                        }
                        None
                    }
                };
                (reply, finished)
            }
        }
    }
}

/// The document title from the PostScript `%%Title:` comment, as a file name.
pub(crate) fn job_title(postscript: &[u8]) -> String {
    let head = &postscript[..postscript.len().min(64 * 1024)];
    let text = String::from_utf8_lossy(head);
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("%%Title:"))
        .map(|t| t.trim().trim_matches(['(', ')']).trim().to_owned())
        .unwrap_or_default();
    let clean: String = title
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') && !c.is_control())
        .take(100)
        .collect();
    let clean = clean.trim();
    let base = if clean.is_empty() { "print" } else { clean };
    // "Microsoft Word - report.docx" -> keep it whole, it is what the user printed
    format!("{base}.pdf")
}

/// PostScript to PDF with Ghostscript.
pub(crate) async fn to_pdf(postscript: Vec<u8>) -> anyhow::Result<Bytes> {
    let mut child = tokio::process::Command::new("gs")
        .args([
            "-q",
            "-dNOPAUSE",
            "-dBATCH",
            "-dSAFER",
            "-sDEVICE=pdfwrite",
            "-sstdout=%stderr",
            "-sOutputFile=-",
            "-f",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("gs stdin"))?;
    let writer = tokio::spawn(async move {
        let r = stdin.write_all(&postscript).await;
        drop(stdin);
        r
    });
    let output = tokio::time::timeout(std::time::Duration::from_secs(120), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("gs timed out"))??;
    writer.await??;
    if !output.status.success() || !output.stdout.starts_with(b"%PDF") {
        anyhow::bail!("gs failed ({})", output.status);
    }
    info!(bytes = output.stdout.len(), "Print job converted to PDF");
    Ok(Bytes::from(output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_become_file_names() {
        assert_eq!(job_title(b"%!PS\n%%Title: (report/2026.docx)\n"), "report2026.docx.pdf");
        assert_eq!(job_title(b"%!PS\n%%Title: Untitled - Notepad\n"), "Untitled - Notepad.pdf");
        assert_eq!(job_title(b"%!PS\n"), "print.pdf");
    }
}
