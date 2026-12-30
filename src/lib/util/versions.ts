import semver from 'semver';

const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

/** The first dotted number of a name: `131.0.6778.204` in `131.0.6778.204-1.1`. */
const DOTTED_NUMBER = /\d+(?:\.\d+)*/;

/**
 * Orders two version names: negative when `left` is the older one, 0 when both
 * name the same version. Semantic versions follow the semver rules. For other
 * names the first dotted number decides, however many parts it has.
 * `semver.coerce` keeps only three of them, so Chromium-style versions such as
 * `131.0.6778.109` and `131.0.6778.204` would count as equal. Names without a
 * number compare as text, and so do two builds of a number that isn't semantic
 * at all, such as `2026.08.06-1` and `2026.08.06-2`.
 */
export function compareVersions(leftName: string, rightName: string): number {
    const left = cleanVersion(leftName);
    const right = cleanVersion(rightName);

    if (semver.valid(left) && semver.valid(right)) {
        return semver.compare(left, right);
    }

    const leftParts = left.match(DOTTED_NUMBER)?.[0].split('.');
    const rightParts = right.match(DOTTED_NUMBER)?.[0].split('.');
    if (!leftParts || !rightParts) {
        return collator.compare(left, right);
    }

    for (let i = 0; i < Math.max(leftParts.length, rightParts.length); i++) {
        const result = collator.compare(leftParts[i] ?? '0', rightParts[i] ?? '0');
        if (result !== 0) {
            return result;
        }
    }
    return semver.coerce(left) && semver.coerce(right) ? 0 : collator.compare(left, right);
}

function cleanVersion(version: string): string {
    return version.replace(/^v/, '').trim();
}
