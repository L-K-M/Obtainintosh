import { fireEvent, render, waitFor } from '@testing-library/svelte';
import { beforeEach, expect, it, vi } from 'vitest';
import Page from './+page.svelte';
import type { App, CheckAttemptState, InstallGuide } from '#lib/types.ts';
import { notifications } from '#lib/util/notifications.ts';
import { windowFocused } from '#lib/util/windowState.ts';

const native = vi.hoisted(() => {
    const listeners = new Map<string, (event: { payload: boolean }) => void>();
    const listen = vi.fn(async (event: string, callback: (event: { payload: boolean }) => void) => {
        listeners.set(event, callback);
        return () => { listeners.delete(event); };
    });
    return {
        listeners,
        listen,
        active: true,
        // What a command answers, for the tests that need more than the defaults.
        answers: {} as Record<string, unknown>,
        invoke: vi.fn(),
        startDragging: vi.fn(async () => {
            // Linux's move grab takes keyboard focus, not active decorations.
            listeners.get('tauri://blur')?.({ payload: false });
        })
    };
});

vi.mock('@tauri-apps/api/window', async (importOriginal) => ({
    ...await importOriginal<typeof import('@tauri-apps/api/window')>(),
    getCurrentWindow: () => ({
        listen: native.listen,
        onFocusChanged: async (callback: (event: { payload: boolean }) => void) => {
            const unlistenBlur = await native.listen('tauri://blur', callback);
            const unlistenFocus = await native.listen('tauri://focus', callback);
            return () => { unlistenBlur(); unlistenFocus(); };
        },
        startDragging: native.startDragging
    })
}));

vi.mock('@tauri-apps/api/event', () => ({ listen: native.listen }));
vi.mock('@tauri-apps/api/core', () => ({
    invoke: native.invoke.mockImplementation(async (command: string) => {
        if (command in native.answers) return native.answers[command];
        if (command === 'is_window_active') return native.active;
        if (command === 'get_all_apps' || command === 'check_for_updates') return [];
        return null;
    })
}));

const APP: App = {
    id: 'my-app',
    name: 'My App',
    source_type: 'forgejo',
    source_url: 'https://git.example.org/anna/my-app',
    asset_filter: null,
    current_version: '1.1.0',
    latest_version: '1.2.0',
    install_path: 'rpm:my-app',
    downloaded: null,
    last_checked: '2026-12-27T10:00:00Z',
    last_check_attempt: null,
    username: null,
    access_token: null
};

const GUIDE: InstallGuide = {
    fileName: 'my-app-1.2.0-1.x86_64.rpm',
    format: 'rpm',
    version: '1.2.0',
    installer: { kind: 'dnf' },
    needsFlatpak: false,
    otherFormat: null
};

beforeEach(() => {
    // svelteTesting() must clean up even with Vitest globals disabled.
    expect(document.querySelector('.window-frame')).toBeNull();
    expect(native.listeners.size).toBe(0);

    native.startDragging.mockClear();
    native.active = true;
    native.answers = {};
    native.invoke.mockClear();
    notifications.clear();
    windowFocused.set(true);
});

it('keeps the title bar active during a native Linux drag', async () => {
    const { container } = render(Page);
    const titleBar = container.querySelector('.title-bar')!;
    await waitFor(() => expect(native.listeners.size).toBeGreaterThan(0));

    await fireEvent.mouseDown(titleBar, { button: 0 });

    expect(native.startDragging).toHaveBeenCalledOnce();
    expect(titleBar.classList.contains('unfocused')).toBe(false);
    expect(container.querySelector('.window-unfocused')).toBeNull();
});

it('shows genuine deactivation and reactivation, including during a drag', async () => {
    const { container } = render(Page);
    const titleBar = container.querySelector('.title-bar')!;
    await waitFor(() => expect(native.listeners.size).toBeGreaterThan(0));
    await fireEvent.mouseDown(titleBar, { button: 0 });

    native.listeners.get('window-activity-changed')?.({ payload: false });
    await waitFor(() => expect(titleBar.classList.contains('unfocused')).toBe(true));

    native.listeners.get('window-activity-changed')?.({ payload: true });
    await waitFor(() => expect(titleBar.classList.contains('unfocused')).toBe(false));
});

it('reads the initial inactive state without waiting for a focus event', async () => {
    native.active = false;
    const { container } = render(Page);

    await waitFor(() => expect(container.querySelector('.window-unfocused')).not.toBeNull());
});

it('installs a finished download only after confirmation and reloads the app list', async () => {
    native.answers = {
        get_all_apps: [APP],
        download_and_install: { message: 'Downloaded My App.', guide: GUIDE }
    };
    const { findByRole, getByRole } = render(Page);

    await fireEvent.click(await findByRole('button', { name: 'Update' }));

    await waitFor(() => expect(getByRole('dialog').textContent).toContain(GUIDE.fileName));
    expect(document.body.textContent).not.toContain('Downloaded My App.');
    expect(native.invoke).not.toHaveBeenCalledWith('install_download', expect.anything());

    native.answers.get_all_apps = [{ ...APP, current_version: '1.2.0' }];
    await fireEvent.click(getByRole('button', { name: 'Install' }));
    await waitFor(() => expect(native.invoke).toHaveBeenCalledWith('install_download', {
        appId: APP.id, version: GUIDE.version, fileName: GUIDE.fileName
    }));
    await waitFor(() => expect(document.body.textContent).toContain('Up to Date'));
});

it('reports a finished download that needs no explanation', async () => {
    native.answers = {
        get_all_apps: [APP],
        download_and_install: { message: 'Opened My App.', guide: null }
    };
    const { findByRole, findByText, queryByRole } = render(Page);

    await fireEvent.click(await findByRole('button', { name: 'Update' }));

    expect(await findByText('Opened My App.')).toBeTruthy();
    expect(queryByRole('dialog')).toBeNull();
});

it('offers to install a cached download, or shows its file', async () => {
    native.answers = {
        get_all_apps: [{ ...APP, downloaded: { version: '1.2.0', path: '/tmp/my-app.rpm' } }],
        get_install_guide: GUIDE,
        reveal_downloaded_file: 'Showing the file.'
    };
    const { findByRole, getByText, queryByRole } = render(Page);
    const folderButton = await findByRole('button', { name: 'Continue with downloaded file' });

    await fireEvent.click(folderButton);
    expect(await findByRole('button', { name: 'Install' })).toBeTruthy();
    expect(native.invoke).not.toHaveBeenCalledWith('reveal_downloaded_file', expect.anything());

    await fireEvent.click(getByText('Cancel'));
    await waitFor(() => expect(queryByRole('dialog')).toBeNull());

    native.answers.get_install_guide = null;
    await fireEvent.click(folderButton);
    await waitFor(() =>
        expect(native.invoke).toHaveBeenCalledWith('reveal_downloaded_file', { appId: 'my-app' })
    );
    expect(queryByRole('dialog')).toBeNull();
});

it('tells an installed program without a version from a missing one', async () => {
    native.answers = {
        get_all_apps: [
            { ...APP, id: 'a', name: 'Installed', current_version: null, install_path: '/opt/a.AppImage' },
            { ...APP, id: 'b', name: 'Missing', current_version: null, install_path: null }
        ]
    };
    const { findByText } = render(Page);

    const status = async (name: string) =>
        (await findByText(name)).closest('tr')!.querySelector('.col-status')!.textContent!.trim();
    expect(await status('Installed')).toBe('Version Unknown');
    expect(await status('Missing')).toBe('Not Installed');
});

it('offers an update that only changes the fourth number of a version', async () => {
    native.answers = {
        get_all_apps: [
            { ...APP, id: 'a', name: 'Old Browser', current_version: '131.0.6778.109', latest_version: '131.0.6778.204' },
            { ...APP, id: 'b', name: 'New Browser', current_version: '131.0.6778.204', latest_version: '131.0.6778.204' }
        ]
    };
    const { findByText } = render(Page);

    const status = async (name: string) =>
        (await findByText(name)).closest('tr')!.querySelector('.col-status')!.textContent!.trim();
    expect(await status('Old Browser')).toBe('Update Available');
    expect(await status('New Browser')).toBe('Up to Date');
});

it('sorts by the status the rows show, starting with what needs attention', async () => {
    const attempt = (state: CheckAttemptState) => ({
        attempted_at: '2026-12-28T10:00:00Z',
        state,
        message: null
    });
    const unchecked = { current_version: null, latest_version: null, last_checked: null };
    const programs: Partial<App>[] = [
        { current_version: null, install_path: null },
        { current_version: '1.2.0' },
        { ...unchecked },
        // Known from an earlier check: an update, and none.
        { last_check_attempt: attempt('failed') },
        { latest_version: null },
        { current_version: '1.2.0', last_check_attempt: attempt('failed') },
        { ...unchecked, last_check_attempt: attempt('unsupported') },
        { current_version: null },
        {},
        { ...unchecked, last_check_attempt: attempt('failed') },
        { ...unchecked }
    ];
    native.answers = {
        get_all_apps: programs.map((program, i) => ({ ...APP, id: `${i}`, name: `Program ${i}`, ...program }))
    };
    const { container, findByText, getByRole } = render(Page);
    await findByText('Program 0');

    await fireEvent.click(getByRole('button', { name: 'Sort by Status' }));

    const shown = [...container.querySelectorAll('td.col-status')].map((cell) => cell.textContent!.trim());
    expect(shown).toEqual([
        'Check Failed',
        'Check Failed (Stale)',
        'Check Failed (Stale)',
        'Unsupported',
        'Update Available',
        'Not Checked',
        'Not Checked',
        'Not Found',
        'Up to Date',
        'Version Unknown',
        'Not Installed'
    ]);
});

it('leaves no selection behind when a dialog opened by keyboard closes', async () => {
    const { findByRole, getByText, queryByRole } = render(Page);
    // Let the check on launch finish, so its dialog is not the one found.
    await waitFor(() => expect(native.invoke).toHaveBeenCalledWith('check_for_updates', expect.anything()));
    await waitFor(() => expect(queryByRole('dialog')).toBeNull());

    await fireEvent.keyDown(window, { key: 'n', ctrlKey: true });
    const dialog = await findByRole('dialog');
    document.getSelection()!.selectAllChildren(getByText('Repository URL'));
    await fireEvent.keyDown(dialog, { key: 'Escape' });

    await waitFor(() => expect(queryByRole('dialog')).toBeNull());
    expect(document.getSelection()!.rangeCount).toBe(0);
});
