<script lang="ts">
    import {onMount, tick} from 'svelte';

    import type {App, InstallGuide, SourceInput, SystemColors} from '#lib/types.ts';
    import AddAppDialog from '#lib/components/dialogs/AddAppDialog.svelte';
    import SettingsPanel from '#lib/components/dialogs/SettingsPanel.svelte';
    import {
        ConfirmDialog,
        ErrorBanner,
        Notification,
        TitleBar,
        getSystem7WindowStyle
    } from '@lkmc/system7-ui';
    import Toolbar from '#lib/components/Toolbar.svelte';
    import AppTable from '#lib/components/AppTable.svelte';
    import UpdateNotice from '#lib/components/UpdateNotice.svelte';

    import {getCurrentWindow} from '@tauri-apps/api/window';
    import {listen} from '@tauri-apps/api/event';
    import {openUrl} from '@tauri-apps/plugin-opener';
    import CheckProgressDialog from '#lib/components/dialogs/CheckProgressDialog.svelte';
    import DownloadProgressDialog from '#lib/components/dialogs/DownloadProgressDialog.svelte';
    import InstallGuideDialog from '#lib/components/dialogs/InstallGuideDialog.svelte';
    import {windowFocused} from '#lib/util/windowState.ts';
    import AboutDialog from '#lib/components/dialogs/AboutDialog.svelte';
    import { WindowManager } from '#lib/windowManager.ts';

    import { appStore } from '#lib/util/appStore.ts';
    import { getErrorMessage } from '#lib/util/errors.ts';
    import { notifications } from '#lib/util/notifications.ts';
    import { clearStrandedSelections } from '#lib/util/strandedSelection.ts';
    import { TauriService } from '#lib/tauri.ts';

    type AddModal = {type: 'add'; app: App | null};
    type ConfirmRemoveModal = {type: 'confirm-remove'; appId: string; appName: string};
    type InstallModal = {type: 'install'; appId: string; guide: InstallGuide};
    type ModalState =
        | AddModal
        | {type: 'settings'}
        | ConfirmRemoveModal
        | InstallModal
        | {type: 'about'}
        | null;

    let activeModal: ModalState = null;
    let isWindowShaded = false;
    let systemColors: SystemColors | null = null;

    interface DownloadProgress {
        appId: string;
        fileName: string;
        downloaded: number;
        total: number | null;
        done: boolean;
    }
    let downloadProgress: DownloadProgress | null = null;

    interface CheckProgress {
        position: number;
        total: number;
        appName: string;
        done: boolean;
    }
    let checkProgress: CheckProgress | null = null;

    $: ({ apps, loading, checking, error } = $appStore);

    // The dialog's visibility follows the store's `checking` flag (which is
    // always cleared, even on errors that skip the backend's done event);
    // events only refine the numbers. Drop a finished run's payload so the
    // next check starts on the barber pole instead of stale counts.
    $: if (!checking && checkProgress) checkProgress = null;

    $: windowStyle = systemColors ? getSystem7WindowStyle(systemColors) : '';

    const appWindow = getCurrentWindow();
    const windowManager = new WindowManager();

    onMount(() => {
        // Load the list, then quietly check for updates in the background
        appStore.loadApps().then(() => appStore.checkForUpdates(true));
        void loadSystemColors();

        const stopClearingSelections = clearStrandedSelections(document.body);

        const unlistenFocus = windowManager.subscribeActivity(windowFocused.set);

        const unlistenProgress = listen<DownloadProgress>('download-progress', (event) => {
            downloadProgress = event.payload.done ? null : event.payload;
        });

        const unlistenCheckProgress = listen<CheckProgress>('check-progress', (event) => {
            checkProgress = event.payload.done ? null : event.payload;
        });

        const unlistenAddApp = appWindow.listen('menu-add-app', () => {
            activeModal = {type: 'add', app: null};
        });

        const unlistenCheckAll = appWindow.listen('menu-check-all', () => {
            appStore.checkForUpdates();
        });

        const unlistenSettings = appWindow.listen('menu-settings', () => {
            activeModal = {type: 'settings'};
        });

        const unlistenAbout = appWindow.listen('menu-about', () => {
            activeModal = {type: 'about'};
        });

        const unlistenImport = appWindow.listen('menu-import-apps', () => {
            void handleImport();
        });

        const unlistenExport = appWindow.listen('menu-export-apps', () => {
            void handleExport();
        });

        // Platforms without a menu bar (Linux) keep its actions reachable as
        // keyboard shortcuts handled here. macOS menu accelerators are
        // Cmd-based and never reach the webview, so these plain Ctrl combos
        // cannot collide with them.
        const onKeyDown = (event: KeyboardEvent) => {
            if (!event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
            // Ignore auto-repeat, and never swap out an already-open modal:
            // focus can sit on a button inside it, not a text field, so a
            // shortcut could otherwise wipe a half-filled form.
            if (event.repeat || activeModal) return;
            // Never hijack keys while the user is typing: Ctrl+N in a field
            // is the classic Emacs-style "next line" binding, and it (or any
            // other shortcut) resetting the dialog would wipe their input.
            const target = event.target;
            const editing =
                target instanceof HTMLInputElement ||
                target instanceof HTMLTextAreaElement ||
                target instanceof HTMLSelectElement ||
                (target instanceof HTMLElement && target.isContentEditable);
            if (editing) return;
            switch (event.key.toLowerCase()) {
                case 'n':
                    activeModal = {type: 'add', app: null};
                    break;
                case 'r':
                    // Leave Ctrl+R to the webview reload during development.
                    if (import.meta.env.DEV) return;
                    appStore.checkForUpdates();
                    break;
                case ',':
                    activeModal = {type: 'settings'};
                    break;
                case 'i':
                    void handleImport();
                    break;
                case 'e':
                    void handleExport();
                    break;
                case 'q':
                    void handleWindowClose();
                    break;
                default:
                    return;
            }
            event.preventDefault();
        };
        window.addEventListener('keydown', onKeyDown);

        // Cleanup on unmount
        return () => {
            window.removeEventListener('keydown', onKeyDown);
            stopClearingSelections();
            unlistenFocus();
            unlistenAddApp.then(fn => fn());
            unlistenCheckAll.then(fn => fn());
            unlistenSettings.then(fn => fn());
            unlistenAbout.then(fn => fn());
            unlistenImport.then(fn => fn());
            unlistenExport.then(fn => fn());
            unlistenProgress.then(fn => fn());
            unlistenCheckProgress.then(fn => fn());
        };
    });

    async function loadSystemColors() {
        try {
            systemColors = await TauriService.getSystemColors();
        } catch {
            systemColors = null;
        }
    }

    function closeModal(modal: Exclude<ModalState, null>) {
        if (activeModal === modal) activeModal = null;
    }

    async function handleAddApp(modal: AddModal, input: SourceInput) {
        const success = await appStore.addApp(input);
        if (success) closeModal(modal);
    }

    function handleEdit(app: App) {
        activeModal = {type: 'add', app};
    }

    async function handleUpdateApp(modal: AddModal) {
        // Dialog handles the actual API call, we just need to refresh
        closeModal(modal);
        await appStore.loadApps();
    }

    async function handleRemove(id: string) {
        activeModal = {
            type: 'confirm-remove',
            appId: id,
            appName: apps.find(a => a.id === id)?.name || ''
        };
    }

    async function confirmRemove(modal: ConfirmRemoveModal) {
        if (!modal.appId) return;

        // Close the dialog regardless of outcome; the store surfaces errors
        // via notifications.
        await appStore.removeApp(modal.appId, modal.appName);
        closeModal(modal);
    }

    function cancelRemove(modal: ConfirmRemoveModal) {
        closeModal(modal);
    }


    async function handleInstall(appId: string) {
        const result = await appStore.downloadAndInstall(appId);
        if (!result) return;
        // A shortcut can open another dialog during the download, and the
        // form in it must not be replaced.
        if (result.guide && !activeModal) {
            activeModal = {type: 'install', appId, guide: result.guide};
        } else {
            notifications.add(result.message, 'success');
        }
    }

    // The menu, the toolbar, and the keyboard all land here, so the guard
    // against starting one of these on top of another operation (or under an
    // open dialog) lives in one place.
    async function handleImport() {
        if (loading || activeModal) return;
        const added = await appStore.importApps();
        // Freshly imported programs have no release information yet; check
        // them the way the launch does, quietly.
        if (added) await appStore.checkForUpdates(true);
    }

    async function handleExport() {
        if (loading || activeModal || apps.length === 0) return;
        await appStore.exportApps();
    }

    async function handleReveal(appId: string) {
        // Without a guide the file is shown right away, which also reports
        // when it is gone.
        const guide = await TauriService.getInstallGuide(appId).catch(() => null);
        if (guide && !activeModal) {
            activeModal = {type: 'install', appId, guide};
        } else {
            await appStore.revealDownload(appId);
        }
    }

    async function installDownload(modal: InstallModal) {
        try {
            await TauriService.installDownload(modal.appId, modal.guide);
        } finally {
            // Refresh both an installed version and a vanished cache entry.
            await appStore.loadApps();
        }
    }

    async function handleOpenUrl(url: string) {
        try {
            await openUrl(url);
        } catch (e) {
            notifications.add(getErrorMessage(e, 'Failed to open URL'), 'error');
        }
    }

    function handleWindowClose() {
        windowManager.close();
    }

    function getAppTableHeightMetrics(): { viewportHeight: number; contentHeight: number } | null {
        const tableBodyContainer = document.querySelector<HTMLDivElement>('.s7-data-table-body-container');
        const tableBody = tableBodyContainer?.querySelector<HTMLTableElement>('table');

        if (!tableBodyContainer || !tableBody) {
            return null;
        }

        return {
            viewportHeight: tableBodyContainer.clientHeight,
            contentHeight: tableBody.getBoundingClientRect().height
        };
    }

    async function handleWindowResizeToFit() {
        // "Fit to Content" (Zoom): grow or shrink the window by the difference
        // between the table's content height and its visible viewport.
        if (isWindowShaded) {
            return;
        }

        await tick();

        const tableHeightMetrics = getAppTableHeightMetrics();
        if (!tableHeightMetrics) {
            return;
        }

        const heightDelta = Math.round(tableHeightMetrics.contentHeight - tableHeightMetrics.viewportHeight);
        await windowManager.resizeHeightBy(heightDelta);
    }

    async function handleWindowShade() {
        isWindowShaded = await windowManager.toggleShade();
    }

    function handleWindowDrag() {
        windowManager.startDragging();
    }
</script>

<div class="window-frame s7-root" class:window-unfocused={!$windowFocused} style={windowStyle}>
    <TitleBar
            title="Obtainintosh"
            focused={$windowFocused}
            closable
            collapsible
            shadeable
            draggable
            onclose={handleWindowClose}
            oncollapse={handleWindowResizeToFit}
            onshade={handleWindowShade}
            ondragstart={handleWindowDrag}
    />

    <div class="notification-stack">
        {#if !isWindowShaded}
            <Notification notifications={$notifications} ondismiss={(id) => notifications.remove(id)} />
        {/if}
        <UpdateNotice />
    </div>

    {#if !isWindowShaded}
        <!-- Main Content -->
        <main class="app-content">
            <Toolbar
                {loading}
                hasApps={apps.length > 0}
                onaddApp={() => activeModal = {type: 'add', app: null}}
                oncheckAll={() => appStore.checkForUpdates()}
                onimport={() => handleImport()}
                onexport={() => handleExport()}
                onsettings={() => activeModal = {type: 'settings'}}
                onabout={() => activeModal = {type: 'about'}}
            />

            {#if error}
                <ErrorBanner message={error} onclose={() => appStore.clearError()} />
            {/if}

            <AppTable
                {apps}
                {loading}
                onopenurl={handleOpenUrl}
                oninstall={handleInstall}
                onreveal={handleReveal}
                onedit={handleEdit}
                onremove={handleRemove}
            />
        </main>
    {/if}

    <!-- Dialogs live inside the .s7-root frame so they inherit the System 7
         font scope and the OS accent variables applied to the frame. -->
    {#if activeModal?.type === 'add'}
        {@const modal = activeModal}
        <AddAppDialog
                app={modal.app}
                onclose={() => closeModal(modal)}
                onadd={(input) => handleAddApp(modal, input)}
                onupdate={() => handleUpdateApp(modal)}
        />
    {:else if activeModal?.type === 'settings'}
        {@const modal = activeModal}
        <SettingsPanel onclose={() => closeModal(modal)}/>
    {:else if activeModal?.type === 'confirm-remove'}
        {@const modal = activeModal}
        <ConfirmDialog
            message="Are you sure you want to remove {modal.appName}?"
            okText="Remove"
            onconfirm={() => confirmRemove(modal)}
            oncancel={() => cancelRemove(modal)}
        />
    {:else if activeModal?.type === 'install'}
        {@const modal = activeModal}
        <InstallGuideDialog
            guide={modal.guide}
            sourceUrl={apps.find(app => app.id === modal.appId)?.source_url}
            oninstall={() => installDownload(modal)}
            onreveal={() => appStore.revealDownload(modal.appId)}
            onclose={() => closeModal(modal)}
        />
    {:else if activeModal?.type === 'about'}
        {@const modal = activeModal}
        <AboutDialog onClose={() => closeModal(modal)} />
    {/if}

    {#if checking}
        <CheckProgressDialog
            position={checkProgress?.position ?? null}
            total={checkProgress?.total ?? null}
            appName={checkProgress?.appName ?? null}
        />
    {/if}

    {#if downloadProgress}
        <DownloadProgressDialog
            fileName={downloadProgress.fileName}
            downloaded={downloadProgress.downloaded}
            total={downloadProgress.total}
        />
    {/if}
</div>

<style>
    .window-frame {
        /* Monochrome System 7 defaults; the OS accent colors fetched at
           runtime override these via the inline style. */
        --system7-color-accent: #000;
        --system7-color-accent-text: #fff;
        --system7-color-highlight: #000;
        --system7-color-highlight-text: #fff;
        --system7-color-success: #000;
        --system7-color-error: #000;
        --system7-color-info: #000;
        /* Height must be explicit here for the main window */
        width: 100vw;
        height: 100vh;
        box-sizing: border-box;
        background: #fff;
        border: 1px solid #000;
        box-shadow: 2px 2px 0 rgba(0, 0, 0, 0.2);
        display: flex;
        flex-direction: column;
    }

    .window-frame :global(.notification.success),
    .window-frame :global(.notification.error),
    .window-frame :global(.notification.info) {
        border-left: 2px solid var(--system7-color-ink, #000);
    }

    .notification-stack {
        position: fixed;
        right: 20px;
        bottom: 20px;
        z-index: var(--system7-z-notification, 1000);
        display: flex;
        flex-direction: column-reverse;
        align-items: flex-end;
        gap: 12px;
    }

    .notification-stack :global(.notification) {
        position: static;
    }

    .app-content {
        flex: 1;
        display: flex;
        flex-direction: column;
        background: #fff;
        overflow: hidden;
        min-height: 0; /* Critical for nested flex scrolling */
    }

    .window-frame :global(.s7-dialog) {
        max-width: calc(100vw - 34px);
    }

    .window-frame :global(.s7-fixed-dialog) {
        max-width: calc(100vw - 96px);
    }
</style>
