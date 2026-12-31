<script lang="ts">
    import { tick } from 'svelte';
    import { Button, ModalDialog } from '@lkmc/system7-ui';
    import type { InstallGuide, PackageFormat } from '#lib/types.ts';
    import { getErrorMessage } from '#lib/util/errors.ts';

    interface Props {
        guide: InstallGuide;
        sourceUrl?: string;
        oninstall: () => Promise<void>;
        onreveal: () => void;
        onclose: () => void;
    }

    let { guide, sourceUrl, oninstall, onreveal, onclose }: Props = $props();
    let phase = $state<'ready' | 'installing' | 'installed' | 'failed'>('ready');
    let failure = $state('');
    let buttons: HTMLDivElement;
    const busy = $derived(phase === 'installing');
    const installer = $derived(guide.installer);
    const source = $derived(repository(sourceUrl));

    const FORMAT_NAMES: Record<PackageFormat, string> = {
        deb: 'a .deb package',
        rpm: 'an .rpm package',
        pacman: 'a pacman package',
        flatpak: 'a Flatpak',
        appimage: 'an AppImage',
        archive: 'an archive'
    };

    // Repository URLs may contain credentials or query parameters.
    function repository(url?: string) {
        if (!url) return null;
        try {
            const { origin, pathname } = new URL(url);
            return origin + pathname;
        } catch {
            return null;
        }
    }

    function close() {
        if (!busy) onclose();
    }

    async function install() {
        if (!installer || busy || phase === 'installed') return;
        phase = 'installing';
        try {
            await oninstall();
            phase = 'installed';
        } catch (error) {
            failure = getErrorMessage(error, 'Installation failed.');
            phase = 'failed';
        }
        // Disabling the focused button during the install loses focus.
        await tick();
        buttons?.querySelector<HTMLButtonElement>('button[data-default]')?.focus();
    }

    function handleKeydown(event: KeyboardEvent) {
        if (event.key !== 'Enter') return;
        if (event.repeat || busy) {
            event.preventDefault();
            return;
        }
        if (event.target instanceof HTMLButtonElement) return;
        event.preventDefault();
        if (phase === 'installed') close();
        else if (installer) void install();
        else onreveal();
    }
</script>

<svelte:window onkeydowncapture={handleKeydown} />

<ModalDialog width="480px" onclose={close}>
    <div class="install-guide">
        {#if phase === 'installed'}
            <p role="status">{guide.fileName} was installed.</p>
            {#if installer?.kind === 'ostree'}
                <p>Restart the computer to use it.</p>
            {/if}
        {:else if busy}
            <p role="status">Installing {guide.fileName}…</p>
        {:else}
            {#if installer}
                <p>Install <bdi>{guide.fileName}</bdi>?</p>
                {#if source}
                    <p>From <bdi>{source}</bdi></p>
                {/if}
                {#if installer.kind === 'appimage'}
                    <p>The AppImage will be copied to {installer.target} and made executable. This replaces any file there with the same name.</p>
                {:else if installer.kind === 'flatpak' && installer.target === 'user'}
                    <p>Flatpak will install this for your account.</p>
                {:else if installer.kind === 'flatpak' && installer.target !== 'system'}
                    <p>Flatpak will use the “{installer.target}” installation.</p>
                {:else}
                    <p>This installs the package and its dependencies for all users. Linux may ask for authorization.</p>
                {/if}
                {#if installer.kind === 'ostree'}
                    {#if installer.target}
                        <p>This replaces {installer.target}.</p>
                    {/if}
                    <p>Restart the computer after installation to use it.</p>
                {/if}
            {:else}
                <p>{guide.fileName} is downloaded.</p>
                {#if guide.needsFlatpak}
                    <p>Install Flatpak first, then restart Obtainintosh.</p>
                {:else if guide.format === null}
                    <p>Open it to install the font.</p>
                {:else if guide.format === 'archive'}
                    <p>Unpack it to use the program. Obtainintosh can't detect unpacked programs.</p>
                {:else}
                    <p>Obtainintosh can't install this file on your system. Open it in the file manager.</p>
                {/if}
            {/if}
            {#if guide.otherFormat}
                <p>The installed version is {FORMAT_NAMES[guide.otherFormat]}. Installing this file will add a second copy.</p>
            {/if}
            {#if phase === 'failed'}
                <p role="alert">{failure}</p>
            {/if}
        {/if}
    </div>
    <div class="button-row" bind:this={buttons}>
        {#if installer && phase !== 'installed'}
            <Button onclick={onreveal} disabled={busy}>Show File</Button>
            <span class="spacer"></span>
            <Button onclick={close} disabled={busy}>Cancel</Button>
            <Button variant="primary" data-default onclick={install} disabled={busy}>
                {phase === 'failed' ? 'Try Again' : 'Install'}
            </Button>
        {:else}
            <span class="spacer"></span>
            {#if installer}
                <Button variant="primary" data-default onclick={close}>Done</Button>
            {:else}
                <Button onclick={close}>Done</Button>
                <Button variant="primary" onclick={onreveal}>Show File</Button>
            {/if}
        {/if}
    </div>
</ModalDialog>

<style>
    .install-guide {
        max-height: calc(100vh - 160px);
        overflow: auto;
    }

    .install-guide p {
        margin: 0 0 10px;
        line-height: 1.3;
        overflow-wrap: anywhere;
    }

    .button-row {
        display: flex;
        align-items: center;
        gap: 8px;
        margin-top: 20px;
    }

    .spacer {
        flex: 1;
    }
</style>
