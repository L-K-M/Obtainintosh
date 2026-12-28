<script lang="ts">
    import { onDestroy } from 'svelte';
    import { Button, ModalDialog } from '@lkmc/system7-ui';
    import type { InstallGuide, PackageFormat } from '#lib/types.ts';

    // Shown on Linux once a file is downloaded. Installing it takes the
    // administrator's password and a tool that depends on the distribution,
    // so this names the command and leaves running it to the user.
    export let guide: InstallGuide;
    export let onreveal: (() => void) | undefined = undefined;
    export let onclose: (() => void) | undefined = undefined;

    const COPIED_LABEL_MS = 2000;

    const FORMAT_NAMES: Record<PackageFormat, string> = {
        deb: 'a .deb package',
        rpm: 'an .rpm package',
        pacman: 'a pacman package',
        flatpak: 'a Flatpak',
        appimage: 'an AppImage',
        archive: 'an archive'
    };

    let commandElement: HTMLElement;
    let copyState: 'idle' | 'copied' | 'failed' = 'idle';
    let copiedTimer: ReturnType<typeof setTimeout> | undefined;

    $: instruction = getInstruction(guide);

    function getInstruction(guide: InstallGuide): string {
        if (guide.format === null) return 'Open it to install the font.';
        if (guide.format === 'archive') {
            return "Unpack it to use the program. Obtainintosh can't see unpacked programs, so the list won't show this version as installed.";
        }
        if (!guide.command) {
            return "Its name contains characters that aren't safe to paste into a terminal. Install it from the file manager.";
        }
        if (guide.format === 'appimage') {
            return 'To install it, run this command in a terminal. It copies the file and makes it executable:';
        }
        return 'To install it, run this command in a terminal:';
    }

    async function copyCommand() {
        if (!guide.command) return;
        clearTimeout(copiedTimer);
        try {
            await navigator.clipboard.writeText(guide.command);
            copyState = 'copied';
            copiedTimer = setTimeout(() => (copyState = 'idle'), COPIED_LABEL_MS);
        } catch {
            // Selected, so that Ctrl+C is all that is left to do.
            getSelection()?.selectAllChildren(commandElement);
            copyState = 'failed';
        }
    }

    // Return activates the outlined button, System 7 style, unless focus is
    // on a button, which keeps its own.
    function handleKeydown(event: KeyboardEvent) {
        if (event.key !== 'Enter' || event.target instanceof HTMLButtonElement) return;
        event.preventDefault();
        if (guide.command) void copyCommand();
        else onreveal?.();
    }

    onDestroy(() => clearTimeout(copiedTimer));
</script>

<svelte:window on:keydown|capture={handleKeydown} />

<ModalDialog width="480px" {onclose}>
    <div class="install-guide">
        <p>{guide.fileName} is downloaded.</p>
        {#if guide.otherFormat}
            <p>
                The installed version is {FORMAT_NAMES[guide.otherFormat]}. Remove it first, or you
                will have the program twice.
            </p>
        {/if}
        {#if guide.needsFlatpak}
            <p>This system doesn't have Flatpak yet. Install the flatpak package first.</p>
        {/if}
        <p>{instruction}</p>
        {#if guide.command}
            <pre bind:this={commandElement} class="command">{guide.command}</pre>
        {/if}
        {#if guide.command && guide.needsRestart}
            <p>Then restart the computer to use it.</p>
        {/if}
        {#if copyState === 'failed'}
            <p role="alert">The command couldn't be copied. It is selected, so press Ctrl+C.</p>
        {/if}
    </div>
    <!-- The outlined button goes last, at the right. -->
    <div class="button-row">
        {#if guide.command}
            <Button onclick={() => onreveal?.()}>Show File</Button>
        {/if}
        <span class="spacer"></span>
        <Button onclick={() => onclose?.()}>Done</Button>
        {#if guide.command}
            <!-- Wide enough for both labels, so that it keeps its place. -->
            <Button variant="primary" onclick={copyCommand} style="min-width: 100px" aria-live="polite">
                {copyState === 'copied' ? 'Copied' : 'Copy'}
            </Button>
        {:else}
            <Button variant="primary" onclick={() => onreveal?.()}>Show File</Button>
        {/if}
    </div>
</ModalDialog>

<style>
    .install-guide p {
        margin: 0 0 10px;
        line-height: 1.3;
        /* File names have no spaces to break at. */
        overflow-wrap: anywhere;
    }

    .command {
        margin: 0 0 10px;
        padding: 6px 8px;
        border: 1px solid var(--system7-color-ink, #000);
        max-height: 140px;
        overflow: auto;
        line-height: 1.2;
        white-space: pre-wrap;
        overflow-wrap: anywhere;
        user-select: all;
        -webkit-user-select: all;
        cursor: text;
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
