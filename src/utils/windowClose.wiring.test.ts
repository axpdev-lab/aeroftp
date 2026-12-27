// SPDX-License-Identifier: GPL-3.0-or-later
import { expect, it } from 'vitest';
import backend from '../../src-tauri/src/lib.rs?raw';

it('keeps main window close pending for guarded Quit unless hiding to tray', () => {
    const handler = backend.slice(backend.indexOf('if let tauri::WindowEvent::CloseRequested'), backend.lastIndexOf('.manage(AppState::new())'));
    expect(handler).toMatch(/if \(cloud_config.enabled \|\| close_to_tray\) && tray_available \{[\s\S]*window.hide\(\);\s*api.prevent_close\(\);\s*\} else \{[^{}]*api.prevent_close\(\);\s*exit_app\(window.app_handle\(\)\);/);
    // A refused quit must leave the Cloud Filter roots connected.
    expect(handler).not.toMatch(/disconnect_all_packaged_roots|cleanup_all_roots/);
    const finish = backend.slice(backend.indexOf('fn finish_exit_on_main_thread'), backend.indexOf('app.exit(0);'));
    expect(finish).toContain('disconnect_all_packaged_roots');
    expect(finish).toContain('cleanup_all_roots');
});
