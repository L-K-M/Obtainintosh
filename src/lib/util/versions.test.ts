import { describe, expect, it } from 'vitest';
import { compareVersions } from './versions';

const order = (left: string, right: string) => Math.sign(compareVersions(left, right));

describe('compareVersions', () => {
    it.each([
        ['1.2.3', '1.2.4'],
        ['1.9.0', '1.10.0'],
        ['1.2.0-beta.2', '1.2.0'],
        ['1.2.0-beta.2', '1.2.0-beta.10'],
        // Chromium-style versions have four numbers, and only the last two
        // change between most releases.
        ['131.0.6778.109', '131.0.6778.204'],
        ['131.0.6778.204', '131.0.6780.1'],
        ['1.2.3.9', '1.2.3.10'],
        ['1.2.3', '1.2.3.1'],
        ['131.0.6778.109', 'v131.0.6778.204-1.1'],
        ['9.0', '10.0'],
        ['20261130123456789', '20261201123456789'],
        // Semver allows no leading zeros, so only the text tells these apart.
        ['2026.08.06', '2026.08.07'],
        ['2026.08.06-1', '2026.08.06-2'],
        ['1.02.3-beta', '1.02.3-rc'],
        ['nightly-a', 'nightly-b']
    ])('puts %s before %s', (older, newer) => {
        expect(order(older, newer)).toBe(-1);
        expect(order(newer, older)).toBe(1);
    });

    it.each([
        ['1.2', '1.2.0'],
        ['1.2.3', '1.2.3.0'],
        ['v1.2.3.4', '1.2.3.4'],
        ['v2026.08.06', '2026.08.06'],
        ['131.0.6778.204', '131.0.6778.204-1.1'],
        ['release-5.3', '5.3.0']
    ])('treats %s and %s as the same version', (left, right) => {
        expect(order(left, right)).toBe(0);
        expect(order(right, left)).toBe(0);
    });
});
