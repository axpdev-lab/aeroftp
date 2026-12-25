// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The address on github.com of an item of the open encrypted folder, whose
 * name there is not the one the page shows: the part of GitHub's own link
 * after `blob/` or `tree/`, branch and encoded path. `null` when the listing
 * gave no link, and the item then has no page to offer.
 */
function onServer(htmlUrl: string | undefined): string | null {
    return /^https:\/\/github\.com\/[^/]+\/[^/]+\/(?:blob|tree)\/([^?#]+)/.exec(htmlUrl ?? '')?.[1] ?? null;
}

/**
 * What the "View on GitHub", "Copy Raw URL" and "File History" entries open for
 * `file`. A folder has its page under `tree/`, and no raw content.
 */
export function githubLinks(
    repo: string,
    file: { path: string; is_dir: boolean; metadata?: Record<string, string> },
    encrypted: boolean,
): ((branch: string) => { view: string; raw: string; history: string }) | null {
    const known = encrypted ? onServer(file.metadata?.html_url) : null;
    if (encrypted && known === null) return null;
    return (branch) => {
        const target = known ?? `${branch}/${file.path.replace(/^\//, '')}`;
        return {
            view: `https://github.com/${repo}/${file.is_dir ? 'tree' : 'blob'}/${target}`,
            raw: `https://raw.githubusercontent.com/${repo}/${target}`,
            history: `https://github.com/${repo}/commits/${target}`,
        };
    };
}
