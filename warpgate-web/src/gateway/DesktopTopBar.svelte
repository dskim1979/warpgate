<script lang="ts" module>
    export type ScaleMode = 'fit' | 'actual'
    export type KeyCombo = 'ctrl-alt-del' | 'win' | 'alt-tab' | 'ctrl-esc' | 'print-screen'
    export interface LiveStats {
        width: number
        height: number
        // Bits per second received from the gateway (pixels + control), measured here.
        bitsPerSecond: number
    }
</script>

<script lang="ts">
    // MOAVI: the web desktop's top bar - state and session info on the left,
    // compact menus (keys, clipboard, view) and actions on the right.
    import { t } from 'common/i18n'
    import {
        faCheck,
        faChevronDown,
        faClipboard,
        faCompress,
        faDesktop,
        faExpand,
        faHardDrive,
        faKeyboard,
        faPowerOff,
        faRotateRight,
    } from '@fortawesome/free-solid-svg-icons'
    import Fa from 'svelte-fa'
    import { ConnectionState } from './lib/ReconnectingWebSocket.svelte'

    interface Props {
        name: string
        kind: string | null
        connState: ConnectionState | null
        attempt: number
        stats: LiveStats | null
        clipboardIn: boolean
        clipboardOut: boolean
        remoteCopied: string | null
        notice: string | null
        // MOAVI: devices - the shared folder of this PC and the PDF printer
        driveMode: string
        canShareDrive: boolean
        driveShared: string | null
        driveNotice: string | null
        printerOn: boolean
        prints: { name: string; url: string }[]
        onShareDrive: () => void
        onUnshareDrive: () => void
        fullscreen: boolean
        scale: ScaleMode
        canReconnect: boolean
        onCombo: (combo: KeyCombo) => void
        onPaste: (text: string) => void
        onType: (text: string) => void
        onCopyRemote: () => void
        onScale: (mode: ScaleMode) => void
        onFullscreen: () => void
        onReconnect: () => void
        onDisconnect: () => void
        // Hands keyboard focus back to the desktop after a menu action.
        onDone: () => void
        menuOpen?: boolean
    }
    let {
        name,
        kind,
        connState,
        attempt,
        stats,
        clipboardIn,
        clipboardOut,
        remoteCopied,
        notice,
        driveMode,
        canShareDrive,
        driveShared,
        driveNotice,
        printerOn,
        prints,
        onShareDrive,
        onUnshareDrive,
        fullscreen,
        scale,
        canReconnect,
        onCombo,
        onPaste,
        onType,
        onCopyRemote,
        onScale,
        onFullscreen,
        onReconnect,
        onDisconnect,
        onDone,
        menuOpen = $bindable(false),
    }: Props = $props()

    type Menu = 'keys' | 'clipboard' | 'devices' | 'view'
    let open: Menu | null = $state(null)
    let pasteText = $state('')
    let bar: HTMLDivElement | undefined = $state()
    let clipInput: HTMLTextAreaElement | undefined = $state()

    // Opening the clipboard popover puts the cursor straight into its text box.
    $effect(() => {
        if (open === 'clipboard' && clipInput) {
            clipInput.focus()
        }
    })

    $effect(() => {
        menuOpen = open !== null
    })

    const connected = $derived(connState === ConnectionState.Connected)
    const tone = $derived(
        connState === ConnectionState.Connected
            ? 'ok'
            : connState === ConnectionState.Connecting || connState === null
              ? 'wait'
              : 'down',
    )
    const stateLabel = $derived(
        connState === ConnectionState.Connected
            ? t('Connected')
            : connState === ConnectionState.Connecting || connState === null
              ? t('Connecting')
              : t('Disconnected'),
    )
    const clipboardAny = $derived(clipboardIn || clipboardOut)
    const devicesAny = $derived(driveMode !== 'off' || printerOn)

    const combos: { id: KeyCombo; label: string }[] = [
        { id: 'ctrl-alt-del', label: 'Ctrl+Alt+Del' },
        { id: 'win', label: 'Win' },
        { id: 'alt-tab', label: 'Alt+Tab' },
        { id: 'ctrl-esc', label: 'Ctrl+Esc' },
        { id: 'print-screen', label: 'Print Screen' },
    ]

    function toggle(menu: Menu) {
        open = open === menu ? null : menu
    }

    function close(refocus = true) {
        open = null
        if (refocus) {
            onDone()
        }
    }

    function formatRate(bps: number): string {
        if (bps >= 1_000_000) {
            return `${(bps / 1_000_000).toFixed(1)} Mbps`
        }
        if (bps >= 1_000) {
            return `${Math.round(bps / 1_000)} kbps`
        }
        return `${Math.round(bps)} bps`
    }

    function onWindowPointerDown(e: PointerEvent) {
        if (open && bar && e.target instanceof Node && !bar.contains(e.target)) {
            open = null
        }
    }

    function onBarKey(e: KeyboardEvent) {
        if (e.key === 'Escape' && open) {
            e.stopPropagation()
            close()
        }
    }
</script>

<svelte:window onpointerdown={onWindowPointerDown} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="wd-bar" bind:this={bar} onkeydown={onBarKey}>
    <div class="left">
        <span class="state {tone}" title={stateLabel}>
            <span class="dot"></span>
            {stateLabel}{#if connState === ConnectionState.Connecting && attempt > 0}
                &nbsp;{t('(attempt {attempt})', { attempt })}{/if}
        </span>
        <span class="sep"></span>
        <span class="name" title={name}>{name}</span>
        {#if kind}
            <span class="kind">{kind}</span>
        {/if}
        {#if connected && stats && stats.width > 0}
            <span class="sep"></span>
            <span class="info" title={t('Desktop resolution')}>{stats.width}×{stats.height}</span>
            <span class="info rate" title={t('Data received from the gateway')}>
                ↓ {formatRate(stats.bitsPerSecond)}
            </span>
        {/if}
    </div>

    <div class="right">
        <div class="menu">
            <button
                type="button"
                class="m-btn"
                class:active={open === 'keys'}
                disabled={!connected}
                aria-haspopup="menu"
                aria-expanded={open === 'keys'}
                onclick={() => toggle('keys')}
            >
                <Fa icon={faKeyboard} fw />
                <span class="lbl">{t('Send keys')}</span>
                <Fa icon={faChevronDown} size="xs" />
            </button>
            {#if open === 'keys'}
                <div class="pop" role="menu">
                    {#each combos as c (c.id)}
                        <button
                            type="button"
                            class="item"
                            role="menuitem"
                            onclick={() => {
                                onCombo(c.id)
                                close()
                            }}
                        >{c.label}</button>
                    {/each}
                </div>
            {/if}
        </div>

        <div class="menu">
            <button
                type="button"
                class="m-btn"
                class:active={open === 'clipboard'}
                disabled={!clipboardAny}
                title={clipboardAny ? '' : t('The clipboard is turned off for this desktop.')}
                aria-haspopup="dialog"
                aria-expanded={open === 'clipboard'}
                onclick={() => toggle('clipboard')}
            >
                <Fa icon={faClipboard} fw />
                <span class="lbl">{t('Clipboard')}</span>
                <Fa icon={faChevronDown} size="xs" />
            </button>
            {#if open === 'clipboard' && clipboardAny}
                <div class="pop clip" role="dialog" aria-label={t('Clipboard')}>
                    <div class="sec">{t('PC → desktop')}</div>
                    {#if clipboardIn}
                        <textarea
                            rows="4"
                            bind:this={clipInput}
                            placeholder={t('Paste or type the text to send.')}
                            bind:value={pasteText}
                        ></textarea>
                        <div class="acts">
                            <button
                                type="button"
                                class="primary"
                                disabled={!pasteText || !connected}
                                title={t('Uses the desktop clipboard, then presses Ctrl+V.')}
                                onclick={() => {
                                    onPaste(pasteText)
                                }}
                            >{t('Send to desktop')}</button>
                            <button
                                type="button"
                                class="ghost"
                                disabled={!pasteText || !connected}
                                title={t('Types the text key by key. Works when the clipboard is blocked.')}
                                onclick={() => onType(pasteText)}
                            >{t('Type it')}</button>
                            {#if pasteText}
                                <button type="button" class="ghost" onclick={() => (pasteText = '')}>{t('Clear')}</button>
                            {/if}
                        </div>
                    {:else}
                        <div class="muted">{t('Pasting into this desktop is turned off.')}</div>
                    {/if}

                    <div class="sec">{t('Desktop → PC')}</div>
                    {#if !clipboardOut}
                        <div class="muted">{t('Copying out of this desktop is turned off.')}</div>
                    {:else if remoteCopied === null}
                        <div class="muted">{t('Copy text in the desktop and it shows up here.')}</div>
                    {:else}
                        <textarea rows="2" readonly value={remoteCopied}></textarea>
                        <div class="acts">
                            <button type="button" class="ghost" onclick={onCopyRemote}>{t('Copy to this PC')}</button>
                        </div>
                    {/if}
                    {#if notice}
                        <div class="notice">{notice}</div>
                    {/if}
                </div>
            {/if}
        </div>

        <div class="menu">
            <button
                type="button"
                class="m-btn"
                class:active={open === 'devices'}
                disabled={!devicesAny}
                title={devicesAny ? '' : t('Devices are turned off for this desktop.')}
                aria-haspopup="dialog"
                aria-expanded={open === 'devices'}
                onclick={() => toggle('devices')}
            >
                <Fa icon={faHardDrive} fw />
                <span class="lbl">{t('Devices')}</span>
                {#if driveShared}<span class="on-dot"></span>{/if}
                <Fa icon={faChevronDown} size="xs" />
            </button>
            {#if open === 'devices' && devicesAny}
                <div class="pop clip" role="dialog" aria-label={t('Devices')}>
                    <div class="sec">{t('Drive (a folder of this PC)')}</div>
                    {#if driveMode === 'off'}
                        <div class="muted">{t('Sharing a folder is turned off for this desktop.')}</div>
                    {:else if !canShareDrive}
                        <div class="muted">{t('This browser cannot share a folder. Use Chrome or Edge.')}</div>
                    {:else if driveShared}
                        <div>{t('Shared as drive {name}', { name: driveShared })}</div>
                        <div class="muted">
                            {driveMode === 'in'
                                ? t('The desktop can read it, not change it.')
                                : driveMode === 'out'
                                  ? t('The desktop can save into it, not read it.')
                                  : t('The desktop can read and save files in it.')}
                        </div>
                        <div class="acts">
                            <button type="button" class="ghost" onclick={() => { onUnshareDrive(); close() }}>{t('Stop sharing')}</button>
                        </div>
                    {:else}
                        <div class="muted">{t('Pick a folder or a drive (a USB stick too); the desktop sees it in File Explorer.')}</div>
                        <div class="acts">
                            <button type="button" class="primary" disabled={!connected}
                                onclick={() => { onShareDrive(); close(false) }}>{t('Share a folder…')}</button>
                        </div>
                    {/if}
                    {#if driveNotice}
                        <div class="notice">{driveNotice}</div>
                    {/if}

                    <div class="sec">{t('Printer')}</div>
                    {#if printerOn}
                        <div class="muted">{t('Print to "MOAVI PDF" in the desktop and the PDF downloads here.')}</div>
                        {#each prints as p (p.url)}
                            <div><a href={p.url} download={p.name}>{p.name}</a></div>
                        {/each}
                    {:else}
                        <div class="muted">{t('Printing is turned off for this desktop.')}</div>
                    {/if}
                </div>
            {/if}
        </div>

        <div class="menu">
            <button
                type="button"
                class="m-btn"
                class:active={open === 'view'}
                aria-haspopup="menu"
                aria-expanded={open === 'view'}
                onclick={() => toggle('view')}
            >
                <Fa icon={faDesktop} fw />
                <span class="lbl">{t('View')}</span>
                <Fa icon={faChevronDown} size="xs" />
            </button>
            {#if open === 'view'}
                <div class="pop" role="menu">
                    <button type="button" class="item" role="menuitemradio" aria-checked={scale === 'fit'}
                        onclick={() => { onScale('fit'); close() }}>
                        <span class="chk">{#if scale === 'fit'}<Fa icon={faCheck} size="xs" />{/if}</span>
                        {t('Fit to window')}
                    </button>
                    <button type="button" class="item" role="menuitemradio" aria-checked={scale === 'actual'}
                        onclick={() => { onScale('actual'); close() }}>
                        <span class="chk">{#if scale === 'actual'}<Fa icon={faCheck} size="xs" />{/if}</span>
                        {t('Actual size (1:1)')}
                    </button>
                    <div class="div"></div>
                    <button type="button" class="item" role="menuitem"
                        onclick={() => { onFullscreen(); close() }}>
                        <span class="chk"></span>
                        {fullscreen ? t('Exit fullscreen') : t('Fullscreen')}
                    </button>
                </div>
            {/if}
        </div>

        <span class="sep"></span>

        <button
            type="button"
            class="i-btn"
            title={t('Reconnect')}
            aria-label={t('Reconnect')}
            disabled={!canReconnect}
            onclick={() => {
                close(false)
                onReconnect()
            }}
        >
            <Fa icon={faRotateRight} fw />
        </button>
        <button
            type="button"
            class="i-btn"
            title={fullscreen ? t('Exit fullscreen') : t('Fullscreen')}
            aria-label={fullscreen ? t('Exit fullscreen') : t('Fullscreen')}
            onclick={() => {
                close(false)
                onFullscreen()
            }}
        >
            <Fa icon={fullscreen ? faCompress : faExpand} fw />
        </button>
        <button
            type="button"
            class="i-btn danger"
            title={t('Disconnect')}
            aria-label={t('Disconnect')}
            onclick={onDisconnect}
        >
            <Fa icon={faPowerOff} fw />
        </button>
    </div>
</div>

<style lang="scss">
    $accent: #12807c;

    .wd-bar {
        height: 32px;
        flex-shrink: 0;
        display: flex;
        align-items: center;
        justify-content: space-between;
        gap: 12px;
        padding: 0 6px 0 12px;
        background: #121518;
        border-bottom: 1px solid rgba(255, 255, 255, 0.07);
        color: #c9ced6;
        font-family: system-ui, -apple-system, 'Segoe UI', 'Malgun Gothic', 'Apple SD Gothic Neo', Roboto, sans-serif;
        font-size: 12px;
        line-height: 1;
        user-select: none;
        position: relative;
        z-index: 20;
    }

    .left,
    .right {
        display: flex;
        align-items: center;
        gap: 8px;
        min-width: 0;
    }
    .right {
        gap: 2px;
        flex-shrink: 0;
    }

    .sep {
        width: 1px;
        height: 14px;
        background: rgba(255, 255, 255, 0.12);
        margin: 0 4px;
        flex-shrink: 0;
    }

    .state {
        display: inline-flex;
        align-items: center;
        gap: 6px;
        white-space: nowrap;
        color: #e6e9ee;
        .dot {
            width: 7px;
            height: 7px;
            border-radius: 50%;
            background: currentColor;
        }
        &.ok .dot {
            background: #2fbf8a;
            box-shadow: 0 0 0 3px rgba(47, 191, 138, 0.18);
        }
        &.wait .dot {
            background: #e0a63a;
            animation: pulse 1.2s ease-in-out infinite;
        }
        &.down .dot {
            background: #e05a4f;
        }
    }

    @keyframes pulse {
        50% {
            opacity: 0.35;
        }
    }

    .name {
        color: #f2f4f7;
        font-weight: 600;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
        min-width: 0;
    }
    .kind {
        font-size: 10px;
        letter-spacing: 0.04em;
        text-transform: uppercase;
        padding: 2px 5px;
        border-radius: 3px;
        color: #7fd3cf;
        background: rgba(18, 128, 124, 0.22);
        flex-shrink: 0;
    }
    .info {
        color: #8d95a1;
        white-space: nowrap;
        font-variant-numeric: tabular-nums;
    }

    button {
        font: inherit;
        color: inherit;
        border: 0;
        background: none;
        cursor: pointer;
        &:disabled {
            opacity: 0.4;
            cursor: default;
        }
        &:focus-visible {
            outline: 2px solid $accent;
            outline-offset: -2px;
        }
    }

    .menu {
        position: relative;
    }

    .m-btn,
    .i-btn {
        height: 24px;
        display: inline-flex;
        align-items: center;
        gap: 5px;
        padding: 0 8px;
        border-radius: 4px;
        color: #c9ced6;
        &:hover:not(:disabled),
        &.active {
            background: rgba(255, 255, 255, 0.08);
            color: #fff;
        }
        &.active {
            box-shadow: inset 0 -2px 0 $accent;
        }
    }
    .i-btn {
        width: 28px;
        padding: 0;
        justify-content: center;
        &.danger:hover {
            background: rgba(224, 90, 79, 0.18);
            color: #ff8a80;
        }
    }

    .pop {
        position: absolute;
        top: calc(100% + 6px);
        right: 0;
        min-width: 180px;
        padding: 4px;
        background: #1a1e23;
        border: 1px solid rgba(255, 255, 255, 0.09);
        border-radius: 6px;
        box-shadow: 0 10px 28px rgba(0, 0, 0, 0.5);
        display: flex;
        flex-direction: column;
    }

    .item {
        display: flex;
        align-items: center;
        gap: 6px;
        text-align: left;
        padding: 7px 10px;
        border-radius: 4px;
        white-space: nowrap;
        &:hover {
            background: rgba(18, 128, 124, 0.28);
            color: #fff;
        }
    }
    .chk {
        width: 12px;
        display: inline-flex;
        color: #5fc9c3;
    }
    .div {
        height: 1px;
        margin: 4px 2px;
        background: rgba(255, 255, 255, 0.08);
    }

    .clip {
        width: 320px;
        padding: 10px 12px 12px;
        gap: 6px;
        user-select: text;
        .sec {
            font-size: 11px;
            font-weight: 600;
            color: #8d95a1;
            margin-top: 4px;
        }
        textarea {
            width: 100%;
            resize: vertical;
            font: inherit;
            font-size: 12px;
            line-height: 1.4;
            color: #e6e9ee;
            background: #0e1114;
            border: 1px solid rgba(255, 255, 255, 0.12);
            border-radius: 4px;
            padding: 6px 8px;
            &:focus {
                outline: none;
                border-color: $accent;
            }
        }
        .acts {
            display: flex;
            gap: 6px;
            flex-wrap: wrap;
        }
        .primary,
        .ghost {
            height: 26px;
            padding: 0 10px;
            border-radius: 4px;
        }
        .primary {
            background: $accent;
            color: #fff;
            &:hover:not(:disabled) {
                background: #169590;
            }
        }
        .ghost {
            background: rgba(255, 255, 255, 0.06);
            &:hover:not(:disabled) {
                background: rgba(255, 255, 255, 0.12);
            }
        }
        .muted {
            color: #8d95a1;
            line-height: 1.4;
        }
        .notice {
            color: #5fc9c3;
            line-height: 1.4;
        }
    }

    // MOAVI: a folder is shared
    .on-dot {
        width: 6px;
        height: 6px;
        border-radius: 50%;
        background: #5fc9c3;
        display: inline-block;
    }

    @media (max-width: 720px) {
        .lbl,
        .info {
            display: none;
        }
    }
</style>
