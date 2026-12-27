// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The newest version of a self-hosted server AeroFTP was tried on, by provider
 * or protocol id: Quick Connect shows it beside the name. Raise it only after a
 * live run on that version (list past one page, upload, download, delete).
 */
const SUPPORTED_SERVER_VERSIONS: ReadonlyMap<string, string> = new Map([
    // 4.0.1, 2026-12-27.
    ['immich', '4.0'],
]);

export const supportedServerVersion = (id: string): string | undefined => SUPPORTED_SERVER_VERSIONS.get(id);
