import { afterEach, beforeEach, expect, it } from 'vitest';
import { clearStrandedSelections } from './strandedSelection';

let stop: () => void;

beforeEach(() => {
    document.body.innerHTML =
        '<main><p id="kept">Kept text</p><p id="dialog">Dialog text</p></main>' +
        '<span id="field"><input><button>Clear</button></span>';
    stop = clearStrandedSelections(document.body);
});

afterEach(() => {
    stop();
    document.getSelection()!.removeAllRanges();
    document.body.innerHTML = '';
});

function element(selector: string): HTMLElement {
    return document.querySelector<HTMLElement>(selector)!;
}

/** Lets the mutation observer run, as the browser does before it renders. */
async function observe() {
    await Promise.resolve();
}

it('clears a caret whose element was removed', async () => {
    document.getSelection()!.collapse(element('#dialog').firstChild, 3);

    element('#dialog').remove();

    // Where the crash came from: the caret moved on to the parent.
    expect(document.getSelection()!.anchorNode).toBe(element('main'));
    await observe();
    expect(document.getSelection()!.rangeCount).toBe(0);
});

it('clears selected text that was partly removed', async () => {
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(element('#kept').firstChild!, 2, element('#dialog').firstChild!, 3);

    element('#dialog').remove();
    await observe();

    expect(selection.rangeCount).toBe(0);
});

it('keeps text selected elsewhere', async () => {
    const selection = document.getSelection()!;
    selection.selectAllChildren(element('#kept'));

    element('#dialog').remove();
    await observe();

    expect(selection.toString()).toBe('Kept text');
});

it('keeps the caret of a focused field when its neighbor is removed', async () => {
    element('input').focus();
    // WebKit reports the caret inside a field as a position in its parent.
    document.getSelection()!.collapse(element('#field'), 0);

    element('#field button').remove();
    await observe();

    expect(document.getSelection()!.rangeCount).toBe(1);
});

it('leaves the selection alone once stopped', async () => {
    document.getSelection()!.collapse(element('#dialog').firstChild, 3);
    stop();

    element('#dialog').remove();
    await observe();

    expect(document.getSelection()!.rangeCount).toBe(1);
});
