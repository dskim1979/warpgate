// MOAVI: the web desktop's shared folder. The user picks a folder of this PC (File System
// Access API, Chromium browsers); the desktop sees it as a drive. The gateway turns the
// desktop's file requests into the operations below and the answers go back as
// `drive_reply` messages (warpgate-protocol-rdp/src/drive.rs).

export type DriveErrorCode =
    | 'not_found'
    | 'exists'
    | 'not_empty'
    | 'not_directory'
    | 'is_directory'
    | 'denied'
    | 'io'

export type DriveOp =
    | { op: 'stat'; path: string }
    | { op: 'list'; path: string }
    | { op: 'read'; path: string; offset: number; length: number }
    | { op: 'write'; path: string; offset: number; data: string }
    | { op: 'create'; path: string; directory: boolean }
    | { op: 'delete'; path: string }
    | { op: 'rename'; from: string; to: string }
    | { op: 'truncate'; path: string; size: number }

export interface DriveEntry {
    name: string
    directory: boolean
    size: number
    modified_ms: number
}

export interface DriveReply {
    error?: DriveErrorCode
    stat?: DriveEntry
    entries?: DriveEntry[]
    data?: string
    written?: number
}

// The File System Access API's directory picker and the parts of it used here, typed
// locally (not every TypeScript DOM lib has them yet).
interface PickerWindow {
    showDirectoryPicker?: (options?: { mode?: 'read' | 'readwrite' }) => Promise<FileSystemDirectoryHandle>
}
interface DirectoryEntries {
    entries(): AsyncIterableIterator<[string, FileSystemHandle]>
}
interface MovableHandle {
    move?: (parent: FileSystemDirectoryHandle, name: string) => Promise<void>
}

/** Can this browser share a folder at all. */
export function driveSupported(): boolean {
    return typeof (window as unknown as PickerWindow).showDirectoryPicker === 'function' && window.isSecureContext
}

class DriveFailure extends Error {
    constructor(public code: DriveErrorCode) {
        super(code)
    }
}

function failureOf(e: unknown): DriveErrorCode {
    if (e instanceof DriveFailure) {
        return e.code
    }
    const name = e instanceof DOMException ? e.name : ''
    switch (name) {
        case 'NotFoundError':
            return 'not_found'
        case 'TypeMismatchError':
            return 'not_directory'
        case 'InvalidModificationError':
            return 'not_empty'
        case 'NotAllowedError':
        case 'SecurityError':
        case 'NoModificationAllowedError':
            return 'denied'
        default:
            return 'io'
    }
}

function toBase64(buf: ArrayBuffer): string {
    const bytes = new Uint8Array(buf)
    let s = ''
    const step = 0x8000
    for (let i = 0; i < bytes.length; i += step) {
        s += String.fromCharCode(...bytes.subarray(i, i + step))
    }
    return btoa(s)
}

function fromBase64(b64: string): Uint8Array<ArrayBuffer> {
    const s = atob(b64)
    const out = new Uint8Array(new ArrayBuffer(s.length))
    for (let i = 0; i < s.length; i++) {
        out[i] = s.charCodeAt(i)
    }
    return out
}

function split(path: string): string[] {
    return path.split('/').filter(p => p.length > 0)
}

// A file being written stays open a moment: the browser's writable stream copies the file on
// open and commits on close, so one per write chunk would copy a large file again and again.
const WRITE_IDLE_MS = 700

export class WebDrive {
    private writers = new Map<string, { w: FileSystemWritableFileStream; timer: number }>()
    private queue: Promise<unknown> = Promise.resolve()

    constructor(
        private root: FileSystemDirectoryHandle,
        readonly writable: boolean,
    ) {}

    get name(): string {
        return this.root.name
    }

    /** Ask the user for a folder; null when they cancel. */
    static async pick(writable: boolean): Promise<WebDrive | null> {
        const picker = (window as unknown as PickerWindow).showDirectoryPicker
        if (!picker) {
            return null
        }
        try {
            const root = await picker({ mode: writable ? 'readwrite' : 'read' })
            return new WebDrive(root, writable)
        } catch (e) {
            if (e instanceof DOMException && e.name === 'AbortError') {
                return null
            }
            throw e
        }
    }

    /** Commit whatever is still open; the share is ending. */
    async close(): Promise<void> {
        for (const path of [...this.writers.keys()]) {
            await this.flush(path)
        }
    }

    /** One operation, answered. Operations run one after another (the desktop's order). */
    handle(op: DriveOp): Promise<DriveReply> {
        const run = this.queue.then(() => this.run(op))
        this.queue = run.catch(() => undefined)
        return run.catch(e => ({ error: failureOf(e) }))
    }

    private async run(op: DriveOp): Promise<DriveReply> {
        switch (op.op) {
            case 'stat':
                await this.flush(op.path)
                return { stat: await this.stat(op.path) }
            case 'list':
                await this.flushUnder(op.path)
                return { entries: await this.list(op.path) }
            case 'read': {
                await this.flush(op.path)
                const file = await (await this.file(op.path)).getFile()
                const end = Math.min(file.size, op.offset + op.length)
                const buf = op.offset >= end ? new ArrayBuffer(0) : await file.slice(op.offset, end).arrayBuffer()
                return { data: toBase64(buf) }
            }
            case 'write': {
                this.needWrite()
                const data = fromBase64(op.data)
                const w = await this.writer(op.path)
                await w.write({ type: 'write', position: op.offset, data })
                return { written: data.byteLength }
            }
            case 'truncate': {
                this.needWrite()
                const w = await this.writer(op.path)
                await w.truncate(op.size)
                return {}
            }
            case 'create': {
                this.needWrite()
                const { dir, name } = await this.parent(op.path)
                if (await this.exists(dir, name)) {
                    throw new DriveFailure('exists')
                }
                if (op.directory) {
                    await dir.getDirectoryHandle(name, { create: true })
                } else {
                    await dir.getFileHandle(name, { create: true })
                }
                return {}
            }
            case 'delete': {
                this.needWrite()
                await this.flush(op.path, true)
                const { dir, name } = await this.parent(op.path)
                await dir.removeEntry(name)
                return {}
            }
            case 'rename':
                this.needWrite()
                await this.flush(op.from)
                await this.rename(op.from, op.to)
                return {}
        }
    }

    private needWrite() {
        if (!this.writable) {
            throw new DriveFailure('denied')
        }
    }

    private async dir(path: string): Promise<FileSystemDirectoryHandle> {
        let dir = this.root
        for (const part of split(path)) {
            dir = await dir.getDirectoryHandle(part)
        }
        return dir
    }

    private async parent(path: string): Promise<{ dir: FileSystemDirectoryHandle; name: string }> {
        const parts = split(path)
        const name = parts.pop()
        if (!name) {
            throw new DriveFailure('denied') // the shared folder itself
        }
        return { dir: await this.dir(parts.join('/')), name }
    }

    private async file(path: string): Promise<FileSystemFileHandle> {
        const { dir, name } = await this.parent(path)
        try {
            return await dir.getFileHandle(name)
        } catch (e) {
            if (e instanceof DOMException && e.name === 'TypeMismatchError') {
                throw new DriveFailure('is_directory')
            }
            throw e
        }
    }

    private async exists(dir: FileSystemDirectoryHandle, name: string): Promise<boolean> {
        try {
            await dir.getFileHandle(name)
            return true
        } catch (e) {
            if (e instanceof DOMException && e.name === 'TypeMismatchError') {
                return true // a folder
            }
            if (e instanceof DOMException && e.name === 'NotFoundError') {
                return false
            }
            throw e
        }
    }

    private async stat(path: string): Promise<DriveEntry> {
        if (split(path).length === 0) {
            return { name: this.root.name, directory: true, size: 0, modified_ms: 0 }
        }
        const { dir, name } = await this.parent(path)
        try {
            const file = await (await dir.getFileHandle(name)).getFile()
            return { name, directory: false, size: file.size, modified_ms: file.lastModified }
        } catch (e) {
            if (e instanceof DOMException && e.name === 'TypeMismatchError') {
                await dir.getDirectoryHandle(name)
                return { name, directory: true, size: 0, modified_ms: 0 }
            }
            throw e
        }
    }

    private async list(path: string): Promise<DriveEntry[]> {
        const dir = await this.dir(path)
        const handles: FileSystemHandle[] = []
        for await (const [, handle] of (dir as unknown as DirectoryEntries).entries()) {
            handles.push(handle)
        }
        return Promise.all(
            handles.map(async (h): Promise<DriveEntry> => {
                if (h.kind === 'directory') {
                    return { name: h.name, directory: true, size: 0, modified_ms: 0 }
                }
                try {
                    const file = await (h as FileSystemFileHandle).getFile()
                    return { name: h.name, directory: false, size: file.size, modified_ms: file.lastModified }
                } catch {
                    return { name: h.name, directory: false, size: 0, modified_ms: 0 }
                }
            }),
        )
    }

    private async rename(from: string, to: string): Promise<void> {
        const src = await this.parent(from)
        const dst = await this.parent(to)
        if (await this.exists(dst.dir, dst.name)) {
            throw new DriveFailure('exists')
        }
        let handle: FileSystemHandle
        try {
            handle = await src.dir.getFileHandle(src.name)
        } catch (e) {
            if (e instanceof DOMException && e.name === 'TypeMismatchError') {
                handle = await src.dir.getDirectoryHandle(src.name)
            } else {
                throw e
            }
        }
        const movable = handle as unknown as MovableHandle
        if (movable.move) {
            await movable.move(dst.dir, dst.name)
            return
        }
        if (handle.kind === 'directory') {
            throw new DriveFailure('io') // no folder move in this browser
        }
        // copy, then remove the original
        const data = await (await (handle as FileSystemFileHandle).getFile()).arrayBuffer()
        const target = await dst.dir.getFileHandle(dst.name, { create: true })
        const w = await target.createWritable()
        await w.write(data)
        await w.close()
        await src.dir.removeEntry(src.name)
    }

    private async writer(path: string): Promise<FileSystemWritableFileStream> {
        const open = this.writers.get(path)
        if (open) {
            window.clearTimeout(open.timer)
            open.timer = window.setTimeout(() => this.idleFlush(path), WRITE_IDLE_MS)
            return open.w
        }
        const handle = await this.file(path)
        const w = await handle.createWritable({ keepExistingData: true })
        this.writers.set(path, { w, timer: window.setTimeout(() => this.idleFlush(path), WRITE_IDLE_MS) })
        return w
    }

    // queued behind the operations, so it never closes a stream a write is using
    private idleFlush(path: string) {
        this.queue = this.queue.then(() => this.flush(path)).catch(() => undefined)
    }

    private async flush(path: string, discard = false): Promise<void> {
        const open = this.writers.get(path)
        if (!open) {
            return
        }
        this.writers.delete(path)
        window.clearTimeout(open.timer)
        try {
            if (discard) {
                await open.w.abort()
            } else {
                await open.w.close()
            }
        } catch {
            // the next operation on the file reports what is wrong with it
        }
    }

    private async flushUnder(path: string): Promise<void> {
        const prefix = split(path).join('/')
        for (const p of [...this.writers.keys()]) {
            if (prefix === '' || p.startsWith(prefix + '/')) {
                await this.flush(p)
            }
        }
    }
}
