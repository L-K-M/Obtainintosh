<script lang="ts">
    import type { App } from '#lib/types.ts';
    import { compareVersions } from '#lib/util/versions.ts';
    import AppRow from './AppRow.svelte';
    import { DataTable } from '@lkmc/system7-ui';


    export let apps: App[] = [];
    export let loading = false;
    export let onopenurl: ((url: string) => void) | undefined = undefined;
    export let oninstall: ((id: string) => void) | undefined = undefined;
    export let onreveal: ((id: string) => void) | undefined = undefined;
    export let onedit: ((app: App) => void) | undefined = undefined;
    export let onremove: ((id: string) => void) | undefined = undefined;

    type SortField = 'name' | 'current' | 'latest' | 'status';
    type SortDirection = 'asc' | 'desc';

    const columns = [
        { key: 'name', label: 'Name', width: '35%', sortable: true, className: 'col-name' },
        { key: 'current', label: 'Current', width: '15%', sortable: true, className: 'col-version' },
        { key: 'latest', label: 'Latest', width: '15%', sortable: true, className: 'col-version' },
        { key: 'status', label: 'Status', width: '20%', sortable: true, className: 'col-status' },
        { key: 'actions', label: 'Actions', width: '15%', className: 'col-actions' }
    ];

    let sortField: SortField = 'name';
    let sortDirection: SortDirection = 'asc';

    const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

    function hasUpdate(app: App): boolean {
        if (!app.current_version || !app.latest_version) return false;

        return compareVersions(app.latest_version, app.current_version) > 0;
    }

    $: sortedApps = [...apps].sort((a, b) => {
        const multiplier = sortDirection === 'asc' ? 1 : -1;
        const result = compareApps(a, b, sortField) * multiplier;
        if (result !== 0) {
            return result;
        }
        return collator.compare(a.name, b.name);
    });

    function compareApps(a: App, b: App, field: SortField): number {
        if (field === 'name') {
            return collator.compare(a.name, b.name);
        }

        if (field === 'current') {
            return compareVersionStrings(a.current_version || '', b.current_version || '');
        }

        if (field === 'latest') {
            return compareVersionStrings(a.latest_version || '', b.latest_version || '');
        }

        return compareStatus(a, b);
    }

    function compareStatus(a: App, b: App): number {
        return statusRank(a) - statusRank(b);
    }

    /** Groups the rows by the status `AppRow` shows, what needs attention first. */
    function statusRank(app: App): number {
        if (app.last_check_attempt?.state === 'failed') {
            return 0;
        }
        if (app.last_check_attempt?.state === 'unsupported') {
            return 1;
        }
        if (hasUpdate(app)) {
            return 2;
        }
        if (!app.last_checked) {
            return 3;
        }
        if (!app.latest_version) {
            return 4;
        }
        if (app.current_version) {
            return 5;
        }
        return app.install_path ? 6 : 7;
    }

    /** Orders versions for sorting, with programs that have none first. */
    function compareVersionStrings(left: string, right: string): number {
        if (!left && !right) {
            return 0;
        }
        if (!left) {
            return -1;
        }
        if (!right) {
            return 1;
        }

        return compareVersions(left, right);
    }

    function setSort(field: string) {
        if (field !== 'name' && field !== 'current' && field !== 'latest' && field !== 'status') {
            return;
        }

        if (sortField === field) {
            sortDirection = sortDirection === 'asc' ? 'desc' : 'asc';
            return;
        }

        sortField = field;
        sortDirection = 'asc';
    }
</script>

<div class="app-table">
    <DataTable
        class="data-view"
        columns={columns}
        sortKey={sortField}
        sortDirection={sortDirection}
        onSort={setSort}
        loading={loading && apps.length === 0}
        empty={!loading && apps.length === 0}
        emptyText="No apps tracked. Click 'Add Program...' to start."
        emptyColspan={5}
    >
        {#each sortedApps as app (app.id)}
            <AppRow
                {app}
                hasUpdate={hasUpdate(app)}
                onopenurl={onopenurl}
                oninstall={oninstall}
                onreveal={onreveal}
                onedit={onedit}
                onremove={onremove}
            />
        {/each}
    </DataTable>
</div>

<style>
    .app-table {
        flex: 1;
        min-height: 0;
        display: flex;
        overflow-x: auto;
        overflow-y: hidden;
    }

    .app-table :global(.data-view) {
        background: #fff;
        min-width: 600px;
        width: 100%;
    }

    .app-table :global(.data-view th.col-name) {
        padding-left: 49px;
    }

    /* The table hides what its cells can't hold, which cut off their help
       balloons. */
    .app-table :global(.data-view td:is(.col-name, .col-status, .col-actions)) {
        overflow: visible;
    }
</style>
