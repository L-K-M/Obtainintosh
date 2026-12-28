import { fireEvent, render, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { InstallGuide } from '#lib/types.ts';
import InstallGuideDialog from './InstallGuideDialog.svelte';

const COMMAND = 'sudo dnf install /home/anna/Downloads/obtainintosh/my-app-1.2.0-1.x86_64.rpm';

const writeText = vi.fn();

function guide(changes: Partial<InstallGuide> = {}): InstallGuide {
    return {
        fileName: 'my-app-1.2.0-1.x86_64.rpm',
        format: 'rpm',
        command: COMMAND,
        needsRestart: false,
        needsFlatpak: false,
        otherFormat: null,
        ...changes
    };
}

beforeEach(() => {
    writeText.mockReset().mockResolvedValue(undefined);
    vi.stubGlobal('navigator', { ...navigator, clipboard: { writeText } });
});

afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
});

it('shows the command and copies it', async () => {
    const onclose = vi.fn();
    const { container, getByText } = render(InstallGuideDialog, { props: { guide: guide(), onclose } });

    expect(container.querySelector('.command')?.textContent).toBe(COMMAND);
    expect(getByText('my-app-1.2.0-1.x86_64.rpm is downloaded.')).toBeTruthy();
    expect(container.textContent).not.toMatch(/restart|Remove it first|Flatpak/);

    vi.useFakeTimers();
    await fireEvent.click(getByText('Copy'));
    await vi.advanceTimersByTimeAsync(0);

    expect(writeText).toHaveBeenCalledExactlyOnceWith(COMMAND);
    expect(getByText('Copied')).toBeTruthy();
    // The dialog stays, so the command can be read or copied again.
    expect(onclose).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(2000);
    expect(getByText('Copy')).toBeTruthy();
});

it('selects the command when it cannot be copied', async () => {
    writeText.mockRejectedValue(new Error('denied'));
    const { getByRole, getByText } = render(InstallGuideDialog, { props: { guide: guide() } });

    await fireEvent.click(getByText('Copy'));

    await waitFor(() => expect(getByRole('alert').textContent).toContain('press Ctrl+C'));
    expect(getSelection()?.toString()).toBe(COMMAND);
});

it('copies on Return, but leaves a focused button its own action', async () => {
    const onclose = vi.fn();
    const { getByRole, getByText } = render(InstallGuideDialog, { props: { guide: guide(), onclose } });

    await fireEvent.keyDown(getByText('Done').closest('button')!, { key: 'Enter' });
    expect(writeText).not.toHaveBeenCalled();

    await fireEvent.keyDown(getByRole('dialog'), { key: 'Enter' });
    expect(writeText).toHaveBeenCalledOnce();
});

it('says what else the system needs', () => {
    const { container } = render(InstallGuideDialog, {
        props: { guide: guide({ needsRestart: true, needsFlatpak: true, otherFormat: 'flatpak' }) }
    });

    expect(container.textContent).toContain('The installed version is a Flatpak. Remove it first');
    expect(container.textContent).toContain("This system doesn't have Flatpak yet.");
    expect(container.textContent).toContain('Then restart the computer to use it.');
});

it.each([
    ['archive', 'Unpack it to use the program.'],
    [null, 'Open it to install the font.'],
    ['rpm', "Its name contains characters that aren't safe to paste into a terminal."]
] as const)('leads to the file when there is no command (%s)', async (format, text) => {
    const onreveal = vi.fn();
    const { container, getByRole, queryByText } = render(InstallGuideDialog, {
        props: { guide: guide({ format, command: null, needsRestart: format === 'rpm' }), onreveal }
    });

    expect(container.textContent).toContain(text);
    expect(container.textContent).not.toContain('restart');
    expect(container.querySelector('.command')).toBeNull();
    expect(queryByText('Copy')).toBeNull();

    await fireEvent.keyDown(getByRole('dialog'), { key: 'Enter' });
    expect(onreveal).toHaveBeenCalledOnce();
});
