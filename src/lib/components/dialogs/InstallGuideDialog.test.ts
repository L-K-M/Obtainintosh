import { fireEvent, render, waitFor } from '@testing-library/svelte';
import { expect, it, vi } from 'vitest';
import type { InstallGuide } from '#lib/types.ts';
import InstallGuideDialog from './InstallGuideDialog.svelte';

function dialog(changes: Partial<InstallGuide> = {}, oninstall = vi.fn(async () => {})) {
    const guide: InstallGuide = {
        fileName: 'my-app-1.2.0-1.x86_64.rpm',
        version: '1.2.0',
        format: 'rpm',
        installer: { kind: 'dnf' },
        needsFlatpak: false,
        otherFormat: null,
        ...changes
    };
    const onclose = vi.fn();
    const onreveal = vi.fn();
    const view = render(InstallGuideDialog, {
        props: { guide, onclose, onreveal, oninstall, sourceUrl: 'https://name:secret@forge.example/apps/tool?key=secret' }
    });
    return { ...view, onclose, onreveal, oninstall };
}

it('names the file, repository and scope before installing', async () => {
    const { container, getByRole, oninstall, onreveal, onclose } = dialog();
    expect(container.textContent).toContain('my-app-1.2.0-1.x86_64.rpm');
    expect(container.textContent).toContain('https://forge.example/apps/tool');
    expect(container.textContent).toContain('all users');
    expect(container.textContent).not.toMatch(/secret|sudo|Copy|restart/);
    await fireEvent.click(getByRole('button', { name: 'Show File' }));
    expect(onreveal).toHaveBeenCalledOnce();
    await fireEvent.click(getByRole('button', { name: 'Cancel' }));
    expect(onclose).toHaveBeenCalledOnce();
    expect(oninstall).not.toHaveBeenCalled();
});

it('waits for the installer and ignores duplicate activation and dismissal while busy', async () => {
    let finish!: () => void;
    const install = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
    const { getByRole, onclose, oninstall, findByRole } = dialog({}, install);
    const button = getByRole('button', { name: 'Install' }) as HTMLButtonElement;
    await fireEvent.keyDown(getByRole('dialog'), { key: 'Enter', repeat: true });
    await fireEvent.keyDown(getByRole('button', { name: 'Cancel' }), { key: 'Enter' });
    expect(oninstall).not.toHaveBeenCalled();
    await fireEvent.keyDown(getByRole('dialog'), { key: 'Enter' });
    expect(getByRole('status').textContent).toContain('Installing');
    expect(button.disabled).toBe(true);
    await fireEvent.click(button);
    await fireEvent.keyDown(getByRole('dialog'), { key: 'Enter' });
    await fireEvent.keyDown(getByRole('dialog'), { key: 'Escape' });
    expect(onclose).not.toHaveBeenCalled();
    expect(oninstall).toHaveBeenCalledOnce();

    finish();
    const done = await findByRole('button', { name: 'Done' });
    expect(getByRole('status').textContent).toContain('was installed');
    await waitFor(() => expect(document.activeElement).toBe(done));
    await fireEvent.click(done);
    expect(onclose).toHaveBeenCalledOnce();
});

it('reports failure, keeps the download available and allows retry', async () => {
    const { getByRole, findByRole, oninstall, onclose } = dialog();
    oninstall.mockRejectedValueOnce('Installation canceled.');
    await fireEvent.click(getByRole('button', { name: 'Install' }));
    expect((await findByRole('alert')).textContent).toBe('Installation canceled.');
    expect(onclose).not.toHaveBeenCalled();
    expect(getByRole('button', { name: 'Show File' })).toBeTruthy();
    await fireEvent.click(getByRole('button', { name: 'Try Again' }));
    expect(oninstall).toHaveBeenCalledTimes(2);
    expect((await findByRole('status')).textContent).toContain('was installed');
});

it('warns about the existing format and a required restart', async () => {
    const { container, getByRole, findByText } = dialog({
        installer: { kind: 'ostree', target: null }, otherFormat: 'flatpak'
    });
    expect(container.textContent).toContain('The installed version is a Flatpak.');
    expect(container.textContent).toContain('Restart the computer after installation');
    await fireEvent.click(getByRole('button', { name: 'Install' }));
    expect(await findByText('Restart the computer to use it.')).toBeTruthy();
});

it.each([
    ['archive', false, 'Unpack it to use the program.'],
    [null, false, 'Open it to install the font.'],
    ['flatpak', true, 'Install Flatpak first'],
    ['rpm', false, "Obtainintosh can't install this file"]
] as const)('keeps manual handling for %s without an installer', async (format, needsFlatpak, text) => {
    const { container, getByRole, queryByRole, onreveal, oninstall } =
        dialog({ format, installer: null, needsFlatpak });
    expect(container.textContent).toContain(text);
    expect(queryByRole('button', { name: 'Install' })).toBeNull();
    await fireEvent.keyDown(getByRole('dialog'), { key: 'Enter' });
    expect(onreveal).toHaveBeenCalledOnce();
    expect(oninstall).not.toHaveBeenCalled();
});
