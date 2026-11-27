<script lang="ts">
    import { t } from 'common/i18n'
    import { Button } from '@sveltestrap/sveltestrap'
    import DesktopTopBar, {
        type KeyCombo,
        type LiveStats,
        type ScaleMode,
    } from './DesktopTopBar.svelte'
    import ConnectingNotice from 'common/ConnectingNotice.svelte'
    import {
        applyDesktopFrame,
        type DesktopFrame,
        decodeDesktopFrame,
        isIncrementalFrame,
        type PreparedFrame,
        type Rect,
    } from 'common/desktopCanvas'
    import { DesktopClipboard, type SyntheticKey } from 'common/desktopClipboard'
    import { codeToScancode } from 'common/desktopInput'
    import { stringifyError } from 'common/errors'
    import InfoBox from 'common/InfoBox.svelte'
    import { handleReauthError } from 'common/reauth'
    import { debounceTime, distinctUntilChanged, Subject } from 'rxjs'
    import { onDestroy, onMount } from 'svelte'
    import { loadTheme } from 'theme'
    import { api, ResponseError, type WebDesktopSessionInfo } from './lib/api'
    import { sessionTabTitle } from './lib/targetTitle'
    import { type DriveOp, driveSupported, WebDrive } from './lib/webDrive'
    import {
        type AccountSwitch,
        accountSwitchFor,
        reloginWith,
        requestedSsoProvider,
    } from './lib/accountSwitch'
    import {
        ConnectionState,
        ReconnectingWebSocket,
    } from './lib/ReconnectingWebSocket.svelte'

    // Match both routes (start & viewer)
    interface Props {
        params: { sessionId?: string; targetId?: string }
    }
    let { params }: Props = $props()

    type ServerMessage =
        | { type: 'connection_state'; state: string }
        | { type: 'resize'; width: number; height: number }
        | { type: 'raw_image'; rect: Rect; data: string }
        | { type: 'jpeg_image'; rect: Rect; data: string }
        | { type: 'copy_rect'; dst: Rect; src_x: number; src_y: number }
        | { type: 'cursor'; rect: Rect; data: string }
        | { type: 'clipboard'; text: string }
        | { type: 'bell' }
        | { type: 'error'; message: string }
        | ({ type: 'drive_request'; call: number } & DriveOp)
        | { type: 'drive_state'; shared: string | null; error: string | null }
        | { type: 'print_job'; name: string; data: string }

    // svelte-ignore state_referenced_locally
    let sessionId = $state(params.sessionId)
    // MOAVI: kept for 다시 연결 once the session itself is gone
    // svelte-ignore state_referenced_locally
    const startTargetId = params.targetId

    let canvas: HTMLCanvasElement | undefined = $state()
    let canvasArea: HTMLDivElement | undefined = $state()
    // Gates the fade-in; set on the first painted batch.
    let painted = $state(false)
    // The whole client goes fullscreen, not just the canvas, so the toolbar (and the
    // disconnect button) stays reachable.
    let rootElement: HTMLDivElement | undefined = $state()
    let isFullscreen = $state(false)
    let ctx: CanvasRenderingContext2D | null = null
    let connectionError: string | null = $state(null)
    let sessionNotFound = $state(false)

    // MOAVI: 403 on a deep link opened while signed in as another account.
    const requestedSso = requestedSsoProvider()
    let accountSwitch: AccountSwitch | null = $state(null)
    let opening = $state(false)
    let sessionInfo = $state<WebDesktopSessionInfo | null>(null)

    // Framebuffer messages are queued off the WS thread and painted in a rAF loop so a
    // burst of updates (e.g. dragging a window) can never block the main thread. Beyond
    // this cap we drop the oldest incremental frames to stay near the live edge.
    const MAX_PENDING_FRAMES = 360
    let pendingFrames: PreparedFrame[] = []
    // Exactly one drain runs at a time, so `pendingFrames` is a true backlog rather than
    // an unbounded pile of in-flight decodes.
    let draining = false
    let rafHandle: number | null = null
    // Latest pointer position, flushed at most once per frame (mousemove fires far faster
    // than we need to forward); button presses/releases are sent immediately.
    let pendingPointer: { x: number; y: number; buttons: number } | null = null

    let ws = $state<ReconnectingWebSocket | undefined>()

    function startStream() {
        if (!sessionId) {
            return
        }
        ws = new ReconnectingWebSocket({
            url: `wss://${location.host}/@warpgate/api/web-desktop/sessions/${sessionId}/stream`,
            onOpen: () => null,
            onMessage: onWsMessage,
        })
        ws.connect()
    }

    function send(msg: unknown) {
        ws?.send(JSON.stringify(msg))
    }

    const clipboard = new DesktopClipboard(
        text => send({ type: 'clipboard', text }),
        (key, down) => send({ type: 'key_event', ...key, down }),
    )

    // MOAVI: clipboard popover in the top bar. Ctrl+V needs the browser's `paste`
    // event and the target's clipboard channel; the popover also works without either.
    const MAX_TYPED_CHARS = 20_000
    let remoteCopied: string | null = $state(null)
    let pasteNotice: string | null = $state(null)
    // MOAVI: the pool's clipboard policy for this target (also enforced server-side)
    const clipboardMode = $derived(sessionInfo?.clipboard ?? 'both')
    const clipboardIn = $derived(clipboardMode === 'in' || clipboardMode === 'both')
    const clipboardOut = $derived(clipboardMode === 'out' || clipboardMode === 'both')
    // MOAVI: the pool's device policy for this target: sharing a folder of this PC (in = the
    // desktop reads it, out = it writes there) and the PDF printer (also enforced server-side)
    const driveMode = $derived(sessionInfo?.drive ?? 'off')
    const canShareDrive = $derived(driveMode !== 'off' && driveSupported())
    const printerOn = $derived(sessionInfo?.printer ?? false)
    let drive: WebDrive | null = null
    let driveShared: string | null = $state(null)
    let driveNotice: string | null = $state(null)
    let prints: { name: string; url: string }[] = $state([])

    async function shareDrive() {
        driveNotice = null
        try {
            const picked = await WebDrive.pick(driveMode === 'out' || driveMode === 'both')
            if (!picked) {
                return
            }
            if (drive) {
                await drive.close()
            }
            drive = picked
            send({ type: 'drive_share', name: picked.name })
        } catch (e) {
            driveNotice = t('The folder could not be shared: {error}', { error: await stringifyError(e) })
        }
    }

    async function unshareDrive() {
        send({ type: 'drive_unshare' })
        await drive?.close()
        drive = null
        driveShared = null
    }

    function onDriveRequest(msg: { call: number } & DriveOp) {
        // another viewer of this session shares the folder
        if (!drive) {
            return
        }
        const { call, ...rest } = msg as { call: number; type?: string } & DriveOp
        delete (rest as { type?: string }).type
        void drive.handle(rest as DriveOp).then(reply => send({ type: 'drive_reply', call, ...reply }))
    }

    function onPrintJob(name: string, data: string) {
        const bin = atob(data)
        const bytes = new Uint8Array(bin.length)
        for (let i = 0; i < bin.length; i++) {
            bytes[i] = bin.charCodeAt(i)
        }
        const url = URL.createObjectURL(new Blob([bytes], { type: 'application/pdf' }))
        const a = document.createElement('a')
        a.href = url
        a.download = name
        a.click()
        prints = [{ name, url }, ...prints].slice(0, 5)
    }

    $effect(() => {
        clipboard.setPolicy(clipboardIn, clipboardOut)
        if (!clipboardOut) {
            remoteCopied = null
        }
    })

    // Keys and pastes aimed at the top bar (its menus, the clipboard textarea) stay
    // in the page instead of going to the desktop.
    function insidePastePanel(e: Event): boolean {
        return e.target instanceof Element && !!e.target.closest('.wd-bar')
    }

    function noticeFor(message: string) {
        pasteNotice = message
        setTimeout(() => {
            if (pasteNotice === message) {
                pasteNotice = null
            }
        }, 3000)
    }

    function pasteToRemote(pasteText: string) {
        if (!clipboardIn || !pasteText || ws?.state !== ConnectionState.Connected) {
            return
        }
        clipboard.pasteText(pasteText)
        noticeFor(t('Pasted into the desktop.'))
        canvas?.focus()
    }

    // Types the text as Unicode key input (X11 Unicode keysyms), so it arrives even
    // when the target's clipboard redirection is turned off.
    function typeToRemote(pasteText: string) {
        if (!clipboardIn || !pasteText || ws?.state !== ConnectionState.Connected) {
            return
        }
        const text = pasteText.replace(/\r\n?/g, '\n')
        if (text.length > MAX_TYPED_CHARS) {
            noticeFor(t('Text is too long to type ({max} characters max).', { max: MAX_TYPED_CHARS }))
            return
        }
        for (const ch of text) {
            const cp = ch.codePointAt(0) ?? 0
            let keysym: number
            if (ch === '\n') {
                keysym = 0xff0d // Enter
            } else if (ch === '\t') {
                keysym = 0xff09 // Tab
            } else if (cp < 0x20) {
                continue
            } else {
                keysym = 0x0100_0000 + cp
            }
            send({ type: 'key_event', keysym, scancode: null, extended: false, down: true })
            send({ type: 'key_event', keysym, scancode: null, extended: false, down: false })
        }
        noticeFor(t('Typed into the desktop.'))
        canvas?.focus()
    }

    async function copyRemoteToLocal() {
        if (!clipboardOut || remoteCopied === null) {
            return
        }
        try {
            await navigator.clipboard.writeText(remoteCopied)
            noticeFor(t('Copied to this PC.'))
        } catch {
            noticeFor(t('The browser blocked the clipboard. Select the text and press Ctrl+C.'))
        }
    }

    function viewportSize(): { width: number; height: number } | null {
        const width = Math.floor(canvasArea?.clientWidth ?? window.innerWidth)
        const height = Math.floor(
            canvasArea?.clientHeight ?? window.innerHeight,
        )
        if (width < 1 || height < 1) {
            return null
        }
        return { width, height }
    }

    interface ViewportSize {
        width: number
        height: number
    }
    // Debounce since every resize is an RDP reactivation
    const resizeRequests = new Subject<ViewportSize>()

    function sendResize(size: ViewportSize) {
        if (ws?.state !== ConnectionState.Connected) {
            return
        }
        send({ type: 'resize', ...size })
    }

    const resizeSubscription = resizeRequests
        .pipe(
            debounceTime(300),
            distinctUntilChanged(
                (a, b) => a.width === b.width && a.height === b.height,
            ),
        )
        .subscribe(sendResize)

    // Pixel frames arrive as binary (see the backend's `ws_payload`); control messages
    // (connection state, resize, copy-rect, clipboard, error) arrive as JSON text.
    function onWsMessage(data: string | ArrayBuffer) {
        if (!ws) {
            return
        }
        rxBytes += typeof data === 'string' ? data.length : data.byteLength
        if (typeof data !== 'string') {
            const frame = decodeBinaryFrame(data)
            if (frame) {
                queueFrame(frame)
            }
            return
        }
        const msg = JSON.parse(data) as ServerMessage
        switch (msg.type) {
            case 'connection_state':
                if (msg.state === 'connected') {
                    ws.state = ConnectionState.Connected
                    const size = viewportSize()
                    if (size) {
                        sendResize(size)
                    }
                    // a new connection to the desktop: tell it about the shared folder again
                    if (drive) {
                        send({ type: 'drive_share', name: drive.name })
                    }
                } else if (msg.state === 'disconnected') {
                    ws.state = ConnectionState.Disconnected
                }
                break
            case 'clipboard':
                clipboard.onRemoteCopy(msg.text)
                if (clipboardOut) {
                    remoteCopied = msg.text
                }
                break
            case 'bell':
                break
            case 'drive_request':
                onDriveRequest(msg)
                break
            case 'drive_state':
                driveShared = msg.shared
                if (msg.error) {
                    driveNotice =
                        msg.error === 'refused'
                            ? t('The desktop does not allow shared drives.')
                            : t('Sharing a folder is turned off for this desktop.')
                    void drive?.close()
                    drive = null
                }
                break
            case 'print_job':
                onPrintJob(msg.name, msg.data)
                break
            case 'error':
                ws.state = ConnectionState.Error
                connectionError = msg.message
                break
            default:
                queueFrame(msg)
        }
    }

    // `[kind: u8][x,y,w,h: u16 LE][pixels…]` — the compact binary framing sent for pixels.
    function decodeBinaryFrame(buf: ArrayBuffer): DesktopFrame | null {
        if (buf.byteLength < 9) {
            return null
        }
        const view = new DataView(buf)
        const rect = {
            x: view.getUint16(1, true),
            y: view.getUint16(3, true),
            width: view.getUint16(5, true),
            height: view.getUint16(7, true),
        }
        const data = new Uint8Array(buf, 9)
        switch (view.getUint8(0)) {
            case 1:
                return { type: 'raw_image', rect, data }
            case 2:
                return { type: 'jpeg_image', rect, data }
            case 3:
                // Cursor sprites aren't composited onto the canvas.
                return null
            case 4:
                // Full-canvas base image sent on attach; never shed from the queue.
                return { type: 'png_image', rect, data, keyframe: true }
            case 5:
                // Lossless resend of a region that stopped changing.
                return { type: 'png_image', rect, data }
            default:
                return null
        }
    }

    // Queue a framebuffer message for the next paint. When we fall behind, shed the
    // oldest droppable frame so the backlog (and per-frame work) stays bounded; structural
    // frames (resize / keyframes) are kept.
    function queueFrame(frame: DesktopFrame) {
        pendingFrames.push(decodeDesktopFrame(frame))
        if (pendingFrames.length > MAX_PENDING_FRAMES) {
            const idx = pendingFrames.findIndex(isIncrementalFrame)
            const [dropped] = pendingFrames.splice(idx === -1 ? 0 : idx, 1)
            // Its decode is already running; nothing else will free the bitmap.
            void dropped?.bitmap?.then(bitmap => bitmap?.close())
        }
    }

    // Paint queued frames. Ordering is owned by applyDesktopFrame; awaiting here keeps
    // the backlog honest so shedding in queueFrame measures real lag, and costs no
    // throughput since decodes were started at arrival. A burst can span several frames.
    async function drain() {
        if (draining || !canvas || !ctx) {
            return
        }
        draining = true
        try {
            // Only what had arrived when this drain started: whatever lands mid-drain is
            // the next frame's work, so a backgrounded tab (no rAF) backs up and sheds
            // instead of painting a surface nobody is looking at.
            for (let budget = pendingFrames.length; budget > 0; budget--) {
                const frame = pendingFrames.shift()
                if (!frame) {
                    break
                }
                await applyDesktopFrame(canvas, ctx, frame)
                // Reveal only once there's something to show, so the canvas fades in with
                // the first real content instead of flashing an empty surface.
                painted = true
                if (
                    frame.type === 'raw_image' ||
                    frame.type === 'png_image' ||
                    frame.type === 'jpeg_image'
                ) {
                    painted = true
                }
            }
        } finally {
            draining = false
        }
    }

    // Single rAF loop: keep the painter fed, then forward the latest pointer.
    function tick() {
        void drain()
        if (pendingPointer) {
            send({ type: 'pointer_event', ...pendingPointer })
            pendingPointer = null
        }
        rafHandle = requestAnimationFrame(tick)
    }

    function toggleFullscreen() {
        if (document.fullscreenElement) {
            void document.exitFullscreen()
        } else {
            void rootElement?.requestFullscreen()
        }
    }

    // MOAVI: 키 보내기 - combos the local OS or browser would otherwise swallow.
    function key(code: string, keysym: number): SyntheticKey {
        const sc = codeToScancode(code)
        return { keysym, scancode: sc?.code ?? 0, extended: sc?.extended ?? false }
    }
    const CTRL = key('ControlLeft', 0xffe3)
    const ALT = key('AltLeft', 0xffe9)
    const COMBOS: Record<KeyCombo, SyntheticKey[]> = {
        'ctrl-alt-del': [CTRL, ALT, key('Delete', 0xffff)],
        win: [key('MetaLeft', 0xffeb)],
        'alt-tab': [ALT, key('Tab', 0xff09)],
        'ctrl-esc': [CTRL, key('Escape', 0xff1b)],
        'print-screen': [key('PrintScreen', 0xff61)],
    }
    function sendCombo(combo: KeyCombo) {
        if (ws?.state !== ConnectionState.Connected) {
            return
        }
        const keys = COMBOS[combo]
        for (const k of keys) {
            send({ type: 'key_event', ...k, down: true })
        }
        for (const k of [...keys].reverse()) {
            send({ type: 'key_event', ...k, down: false })
        }
    }

    // MOAVI: live info for the top bar, measured in this page only: the desktop's
    // resolution and the data rate actually received from the gateway.
    let rxBytes = 0
    let stats: LiveStats | null = $state(null)
    let statsAt = performance.now()
    const statsTimer = setInterval(() => {
        const now = performance.now()
        const seconds = (now - statsAt) / 1000
        statsAt = now
        const bits = rxBytes * 8
        rxBytes = 0
        stats = {
            width: canvas?.width ?? 0,
            height: canvas?.height ?? 0,
            bitsPerSecond: seconds > 0 ? bits / seconds : 0,
        }
    }, 1000)

    // MOAVI: 화면 - fit the desktop into the window, or show it pixel for pixel.
    const SCALE_KEY = 'moavi-desktop-scale'
    function loadScale(): ScaleMode {
        try {
            return localStorage.getItem(SCALE_KEY) === 'actual' ? 'actual' : 'fit'
        } catch {
            return 'fit'
        }
    }
    let scale: ScaleMode = $state(loadScale())
    function setScale(mode: ScaleMode) {
        scale = mode
        try {
            localStorage.setItem(SCALE_KEY, mode)
        } catch {
            // per-viewer convenience only
        }
    }

    // MOAVI: 다시 연결 - reattach to the session; if it is gone, open a new one for
    // the same desktop (only when this page started it).
    let reconnecting = $state(false)
    async function reconnect() {
        if (reconnecting) {
            return
        }
        reconnecting = true
        ws?.close()
        ws = undefined
        connectionError = null
        sessionNotFound = false
        try {
            try {
                if (!sessionId) {
                    throw new Error('no session')
                }
                sessionInfo = await api.getWebDesktopSession({ sessionId })
            } catch (e) {
                if (!startTargetId) {
                    throw e
                }
                await startSession(startTargetId)
                sessionInfo = await api.getWebDesktopSession({ sessionId: sessionId! })
            }
            startStream()
        } catch (e) {
            if (await handleReauthError(e)) {
                return
            }
            connectionError = await stringifyError(e)
            if (e instanceof ResponseError && e.response.status === 404) {
                sessionNotFound = true
            }
        } finally {
            reconnecting = false
        }
    }

    // MOAVI: in full screen the bar slides away and comes back when the pointer
    // touches the top edge (or while a menu is open).
    let barMenuOpen = $state(false)
    let barPeek = $state(false)
    let barHover = false
    let peekTimer: ReturnType<typeof setTimeout> | null = null
    function peekBar(ms: number) {
        barPeek = true
        if (peekTimer) {
            clearTimeout(peekTimer)
        }
        peekTimer = setTimeout(() => {
            if (!barHover) {
                barPeek = false
            }
        }, ms)
    }
    function onRootPointerMove(e: MouseEvent) {
        if (isFullscreen && e.clientY <= 4) {
            peekBar(1500)
        }
    }
    $effect(() => {
        if (isFullscreen) {
            peekBar(2500)
        }
    })
    const barHidden = $derived(isFullscreen && !barPeek && !barMenuOpen)

    // RFB button mask: bit0=left, bit1=middle, bit2=right
    function rfbButtons(e: MouseEvent): number {
        let mask = 0
        if (e.buttons & 1) {
            mask |= 1
        }
        if (e.buttons & 4) {
            mask |= 2
        }
        if (e.buttons & 2) {
            mask |= 4
        }
        return mask
    }

    function canvasCoords(e: MouseEvent): { x: number; y: number } {
        if (!canvas) {
            return { x: 0, y: 0 }
        }
        const r = canvas.getBoundingClientRect()
        const x = Math.round((e.clientX - r.left) * (canvas.width / r.width))
        const y = Math.round((e.clientY - r.top) * (canvas.height / r.height))
        return { x: Math.max(0, x), y: Math.max(0, y) }
    }

    // Coalesce high-frequency moves: keep only the latest, forwarded once per frame by `tick`.
    function onPointerMove(e: MouseEvent) {
        const { x, y } = canvasCoords(e)
        pendingPointer = { x, y, buttons: rfbButtons(e) }
    }

    // Button transitions must not be delayed or coalesced away, so send them immediately.
    function onPointerButton(e: MouseEvent) {
        clipboard.flush()
        const { x, y } = canvasCoords(e)
        pendingPointer = null
        send({ type: 'pointer_event', x, y, buttons: rfbButtons(e) })
    }

    function onWheel(e: WheelEvent) {
        e.preventDefault()
        const { x, y } = canvasCoords(e)
        // delta is a signed notch count: positive = up / right.
        if (e.deltaY !== 0) {
            send({
                type: 'wheel_event',
                x,
                y,
                vertical: true,
                delta: e.deltaY < 0 ? 1 : -1,
            })
        }
        if (e.deltaX !== 0) {
            send({
                type: 'wheel_event',
                x,
                y,
                vertical: false,
                delta: e.deltaX > 0 ? 1 : -1,
            })
        }
    }

    // Map a KeyboardEvent to an X11 keysym.
    function keysym(e: KeyboardEvent): number | null {
        const special: Record<string, number> = {
            Backspace: 0xff08,
            Tab: 0xff09,
            Enter: 0xff0d,
            Escape: 0xff1b,
            Delete: 0xffff,
            Home: 0xff50,
            ArrowLeft: 0xff51,
            ArrowUp: 0xff52,
            ArrowRight: 0xff53,
            ArrowDown: 0xff54,
            PageUp: 0xff55,
            PageDown: 0xff56,
            End: 0xff57,
            Insert: 0xff63,
            Shift: 0xffe1,
            Control: 0xffe3,
            Alt: 0xffe9,
            Meta: 0xffeb,
            CapsLock: 0xffe5,
            ' ': 0x0020,
        }
        const specialKey = special[e.key]
        if (specialKey) {
            return specialKey
        }
        if (
            e.key.startsWith('F') &&
            e.key.length <= 3 &&
            !Number.isNaN(Number(e.key.slice(1)))
        ) {
            return 0xffbe + (Number(e.key.slice(1)) - 1) // F1 = 0xffbe
        }
        if (e.key.length === 1) {
            // Latin-1 / ASCII keysyms equal the code point
            return e.key.charCodeAt(0)
        }
        return null
    }

    // RDP uses scancodes and VNC uses the keysym since RFB has no scancodes
    function onKey(e: KeyboardEvent, down: boolean) {
        if (insidePastePanel(e)) {
            return
        }
        clipboard.onKey(e, down)
        // The paste combo is left alone so the browser still fires its own `paste`,
        // which is the only way to read the clipboard without a permission prompt.
        // `onPaste` replays the keystroke.
        if (clipboard.isPasteCombo(e)) {
            return
        }
        const ks = keysym(e)
        const scancode = codeToScancode(e.code)
        if (ks === null && !scancode) {
            return
        }
        e.preventDefault()
        send({
            type: 'key_event',
            keysym: ks,
            scancode: scancode?.code ?? null,
            extended: scancode?.extended ?? false,
            down,
        })
    }

    function onPaste(e: ClipboardEvent) {
        if (insidePastePanel(e) || ws?.state !== ConnectionState.Connected) {
            return
        }
        clipboard.onPaste(e)
    }

    async function disconnect() {
        ws?.close()
        if (sessionId) {
            try {
                await api.deleteWebDesktopSession({ sessionId })
            } catch {
                // ignore
            }
        }
        window.close()
    }

    async function startSession(targetId: string): Promise<void> {
        const size = viewportSize()
        const { sessionId: id } = await api.createWebDesktopSession({
            createWebDesktopSessionBody: {
                targetId,
                width: size?.width,
                height: size?.height,
            },
        })
        sessionId = id
        history.replaceState(history.state, '', `#/web-desktop/${id}`)
    }

    let resizeObserver: ResizeObserver | undefined

    onMount(async () => {
        if (canvas) {
            // Every tile is opaque (the backends force alpha to 255), so skip blending.
            ctx = canvas.getContext('2d', { alpha: false })
        }
        if (canvasArea) {
            resizeObserver = new ResizeObserver(() => {
                const size = viewportSize()
                if (size) {
                    resizeRequests.next(size)
                }
            })
            resizeObserver.observe(canvasArea)
        }
        rafHandle = requestAnimationFrame(tick)
        try {
            if (!sessionId && params.targetId) {
                opening = true
                try {
                    await startSession(params.targetId)
                } finally {
                    opening = false
                }
            }
            if (!sessionId) {
                sessionNotFound = true
                return
            }
            sessionInfo = await api.getWebDesktopSession({ sessionId })
        } catch (e) {
            if (await handleReauthError(e)) {
                return
            }
            const sw = await accountSwitchFor(e, requestedSso)
            if (sw) {
                accountSwitch = sw
                if (sw.kind === 'switch' && sw.auto) {
                    await reloginWith(sw.provider)
                }
                return
            }
            connectionError = await stringifyError(e)
            if (e instanceof ResponseError && e.response.status === 404) {
                sessionNotFound = true
            }
            return
        }
        startStream()
    })

    // MOAVI: the tab shows the desktop's name, e.g. "rocky-01 (RDP) · 보안 게이트웨이"
    $effect(() => {
        const info = sessionInfo
        if (info) {
            sessionTabTitle(info.targetName, info.targetKind).then(title => {
                document.title = title
            })
        }
    })

    onDestroy(() => {
        ws?.close()
        resizeObserver?.disconnect()
        resizeSubscription.unsubscribe()
        clearInterval(statsTimer)
        if (peekTimer) {
            clearTimeout(peekTimer)
        }
        if (rafHandle !== null) {
            cancelAnimationFrame(rafHandle)
        }
    })

    loadTheme('dark')
</script>

<svelte:window
    onkeydown={e => onKey(e, true)}
    onkeyup={e => onKey(e, false)}
    onpaste={onPaste}
    onblur={() => clipboard.onBlur()}
/>
<!-- Tracked via the event rather than a local toggle, so leaving fullscreen with Esc
     (which fires no click) still updates the button. -->
<svelte:document
    onfullscreenchange={() => (isFullscreen = !!document.fullscreenElement)}
/>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
    class="desktop-web-client d-flex flex-column"
    class:fs={isFullscreen}
    bind:this={rootElement}
    onmousemove={onRootPointerMove}
>
    <div
        class="bar-wrap"
        class:hidden={barHidden}
        onmouseenter={() => {
            barHover = true
        }}
        onmouseleave={() => {
            barHover = false
            if (isFullscreen) {
                peekBar(800)
            }
        }}
    >
        <DesktopTopBar
            name={sessionInfo?.targetName ?? ''}
            kind={sessionInfo?.targetKind ?? null}
            connState={sessionNotFound || connectionError
                ? ConnectionState.Disconnected
                : (ws?.state ?? ConnectionState.Connecting)}
            attempt={ws?.attempt ?? 0}
            {stats}
            {clipboardIn}
            {clipboardOut}
            {remoteCopied}
            notice={pasteNotice}
            {driveMode}
            {canShareDrive}
            {driveShared}
            {driveNotice}
            {printerOn}
            {prints}
            onShareDrive={shareDrive}
            onUnshareDrive={unshareDrive}
            fullscreen={isFullscreen}
            {scale}
            canReconnect={!reconnecting && !opening && !!(sessionId || startTargetId)}
            onCombo={sendCombo}
            onPaste={pasteToRemote}
            onType={typeToRemote}
            onCopyRemote={copyRemoteToLocal}
            onScale={setScale}
            onFullscreen={toggleFullscreen}
            onReconnect={reconnect}
            onDisconnect={disconnect}
            onDone={() => canvas?.focus()}
            bind:menuOpen={barMenuOpen}
        />
    </div>

    {#if opening}
        <ConnectingNotice />
    {/if}

    {#if accountSwitch}
        <div class="mx-3 mt-3">
            <InfoBox variant="warning">
                {#if accountSwitch.kind === 'denied'}
                    {t('You do not have access to this desktop.')}
                {:else if accountSwitch.auto}
                    {t('Signing in again with {name}...', { name: accountSwitch.label })}
                {:else}
                    {@const sw = accountSwitch}
                    <div>{t('You are signed in with a different account.')}</div>
                    <Button
                        color="primary"
                        size="sm"
                        class="mt-2"
                        onclick={() => reloginWith(sw.provider)}
                    >
                        {t('Sign in again with {name}', { name: sw.label })}
                    </Button>
                {/if}
            </InfoBox>
        </div>
    {/if}

    {#if connectionError}
        <div class="mx-3 mt-3">
            <InfoBox variant="warning">
                {#if sessionNotFound}
                    {t('Session not found. It may have expired or been closed.')}
                {:else}
                    {connectionError}
                {/if}
            </InfoBox>
        </div>
    {/if}

    <div
        bind:this={canvasArea}
        class="canvas-area flex-grow-1"
        class:actual={scale === 'actual'}
    >
        <canvas
            bind:this={canvas}
            class:painted
            tabindex="0"
            onmousemove={onPointerMove}
            onmousedown={onPointerButton}
            onmouseup={onPointerButton}
            onwheel={onWheel}
            oncontextmenu={e => e.preventDefault()}
        ></canvas>
    </div>
</div>

<style lang="scss">
    :global(body) {
        margin: 0;
        overflow: hidden;
    }

    .desktop-web-client {
        height: 100vh;
        background: #0b0d0f;
        position: relative;
    }

    .bar-wrap {
        flex-shrink: 0;
        transition: transform 0.18s ease;
    }

    // Full screen: the bar floats over the desktop so the desktop keeps the whole
    // screen, and slides away until the pointer reaches the top edge.
    .fs .bar-wrap {
        position: absolute;
        top: 0;
        left: 0;
        right: 0;
        z-index: 30;
        box-shadow: 0 2px 12px rgba(0, 0, 0, 0.45);
        &.hidden {
            transform: translateY(-100%);
        }
    }

    .canvas-area {
        overflow: auto;
        display: flex;
        min-height: 0;
    }

    canvas {
        image-rendering: pixelated;
        max-width: 100%;
        max-height: 100%;
        // Centred when smaller than the area, scrollable from the top-left when larger.
        margin: auto;
        flex-shrink: 0;
        outline: none;

        // Hidden until the first frame is painted, so the desktop eases in instead of
        // snapping from a blank surface.
        opacity: 0;
        transition: opacity 0.5s ease-in-out;

        &.painted {
            opacity: 1;
        }
    }

    .canvas-area.actual canvas {
        max-width: none;
        max-height: none;
    }
</style>
