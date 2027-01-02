/**
 * Clears a selection whose content has just left the page.
 *
 * Removing the element that holds the caret or the selected text, such as a
 * closing dialog, moves the selection to the element's parent. Nobody can see
 * it there, but WebKitGTK still reports it to assistive technology. If it lies
 * past the end of the parent's accessible text, the web process aborts and the
 * window freezes: https://bugs.webkit.org/show_bug.cgi?id=279313.
 *
 * WebKit reports selections when it renders, and mutation observers run before
 * that, so the selection is always gone in time.
 *
 * Returns a function that stops the clearing.
 */
export function clearStrandedSelections(root: Node): () => void {
    const observer = new MutationObserver((records) => {
        const selection = document.getSelection();
        if (!selection?.rangeCount) return;

        // The caret of a focused field is reported as a position in the
        // field's parent too, and must survive a change beside the field.
        if (isTextField(document.activeElement)) return;

        const stranded = records.some(
            ({ target, removedNodes }) =>
                removedNodes.length > 0 &&
                (target === selection.anchorNode || target === selection.focusNode)
        );
        if (stranded) selection.removeAllRanges();
    });
    observer.observe(root, { childList: true, subtree: true });

    return () => observer.disconnect();
}

function isTextField(element: Element | null): boolean {
    return (
        element instanceof HTMLInputElement ||
        element instanceof HTMLTextAreaElement ||
        (element instanceof HTMLElement && element.isContentEditable)
    );
}
