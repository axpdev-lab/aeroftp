// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// #1523 CodeRabbit: the profile binding of a scope under the login folder
// came back with no anchor. The re-unlock after a cache miss then never
// matched the session's vault and opened the ad-hoc dialog, and the locked
// prompt opened at the root.

import { expect, it, vi } from 'vitest';
import { transformWithOxc } from 'vite';
import app from '../App.tsx?raw';
import { isLoginRelativeScope, normCryptScope, placeRemotePath, placeUnderLoginFolder, profileOverlayScope } from './cryptScope';
import { overlayAnchor } from './cryptUnlockTarget';
import { normalizeOverlayAnchor } from './overlayScope';
import { isOverlayOfProfile } from './profileOverlayUnlock';

function block(start: string, end: string): string {
    const a = app.indexOf(start);
    const b = app.indexOf(end, a);
    if (a < 0 || b < 0) throw new Error(`Missing production block: ${start}`);
    return app.slice(a, b);
}

const helpers = (await transformWithOxc([
    block('  const placeRemote =', '  // The login folder of the live session'),
    block('  const getEnabledProfileOverlay =', '  // Cheap, side-effect-free probe'),
].join('\n'), 'profile-overlay.ts')).code;
const prompt = (await transformWithOxc(block('  const openLockedOverlayUnlockPrompt =', '  // Where an ad-hoc unlock dialog opens'), 'locked-prompt.ts')).code;
const reunlock = (await transformWithOxc(block('    if (sess?.savedServerId) {', '    // Ad-hoc overlay (no saved profile)'), 're-unlock.ts')).code;

const sftp = { id: 'S', username: 'u', protocol: 'sftp', initialPath: 'docs', aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '' } };

function overlayOf(loginFolder: string | Error, profile: object = sftp, place = async (path: string) => path) {
    const invoke = vi.fn(async (cmd: string, args?: { path: string }) => {
        if (cmd === 'provider_place_path') return place(args!.path);
        if (cmd === 'provider_gui_overlay_epoch') return 5;
        if (cmd !== 'provider_login_folder') throw new Error('cache miss');
        if (loginFolder instanceof Error) throw loginFolder;
        return loginFolder;
    });
    const deps = { invoke, loadSavedServerProfiles: async () => [profile], isLoginRelativeScope, placeUnderLoginFolder, placeRemotePath, profileOverlayScope, normalizeOverlayAnchor };
    const getEnabledProfileOverlay = new Function(...Object.keys(deps), `${helpers}; return getEnabledProfileOverlay;`)(...Object.values(deps));
    return { invoke, getEnabledProfileOverlay };
}

async function promptScope(loginFolder: string | Error) {
    const { getEnabledProfileOverlay } = overlayOf(loginFolder);
    const setShowRcloneCryptUnlock = vi.fn();
    const deps = { getEnabledProfileOverlay, isLoginRelativeScope, overlayAnchor, setShowAeroCryptUnlock: vi.fn(), setShowRcloneCryptUnlock };
    const open = new Function(...Object.keys(deps), `${prompt}; return openLockedOverlayUnlockPrompt;`)(...Object.values(deps));
    await open({ savedServerId: 'S', kind: 'rclone-crypt' });
    return setShowRcloneCryptUnlock.mock.calls[0]?.[0];
}

it('places the binding of a scope under the login folder through the live session', async () => {
    expect(await overlayOf('/home/u').getEnabledProfileOverlay('S')).toEqual({ kind: 'rclone-crypt', anchor: '/home/u/docs' });
    // Unplaced, it keeps the form SFTP and SCP resolve, never the root.
    expect(await overlayOf(new Error('no session')).getEnabledProfileOverlay('S')).toEqual({ kind: 'rclone-crypt', anchor: '~/docs' });
});

// WebDAV with a files root found at connect: the binding names `/Vault`, the
// panel and the session scope `<root>Vault`, so the re-unlock compares one folder.
it('spells the binding folder as the session spells it', async () => {
    const root = '/remote.php/dav/files/alice';
    const nextcloud = async (path: string) => (path === root || path.startsWith(`${root}/`) ? path : `${root}${path}`);
    const murena = { id: 'S', username: 'alice', protocol: 'webdav', providerId: 'murena', initialPath: `${root}/`, aeroCryptOverlay: { enabled: true, kind: 'rclone-crypt', remoteScope: '/Vault' } };
    expect(await overlayOf(new Error('unused'), murena, nextcloud).getEnabledProfileOverlay('S')).toEqual({ kind: 'rclone-crypt', anchor: `${root}/Vault` });
    // The whole account stays the whole account.
    const whole = { ...murena, aeroCryptOverlay: { ...murena.aeroCryptOverlay, remoteScope: '' } };
    expect(await overlayOf(new Error('unused'), whole, nextcloud).getEnabledProfileOverlay('S')).toEqual({ kind: 'rclone-crypt', anchor: null });
});

// The folder an overlay reports back is placed too: a re-arm from the key
// cache and an apply both answer the folder they were given (`/Vault`), and the
// panel, the badge and the crossing check compare it with full panel paths.
const nextcloudRoot = '/remote.php/dav/files/alice';
const nextcloudPlace = async (path: string) => (path === nextcloudRoot || path.startsWith(`${nextcloudRoot}/`) ? path : `${nextcloudRoot}${path}`);
const placeRemoteCode = (await transformWithOxc(block('  const placeRemote =', '  // A binding scope as the panel lists it'), 'place-remote.ts')).code;

it('binds a re-armed overlay in the spelling of the session', async () => {
    const rearmCode = (await transformWithOxc(block('          const rearm = await invoke<', '        } catch {'), 're-arm.ts')).code;
    const run = async (place: (path: string) => Promise<string>) => {
        const invoke = vi.fn(async (cmd: string, args?: { path: string }) => {
            if (cmd === 'provider_rearm_cached_crypt_overlay') return { scope: '/Vault', kind: 'rclone-crypt', guiOverlayEpoch: 5 };
            if (cmd === 'provider_place_path') return place(args!.path);
            if (cmd === 'provider_gui_overlay_epoch') return 5;
            throw new Error(`unexpected ${cmd}`);
        });
        const bindSessionCryptOverlay = vi.fn();
        const deps = { invoke, savedId: 'S', placeRemotePath, cryptOverlaySentinel: (kind: string, owner: string) => `provider-overlay:${kind}:${owner}`,
            setAeroCryptVaultId: vi.fn(), setRcloneCryptVaultId: vi.fn(), setCryptOverlayOwner: vi.fn(), bindSessionCryptOverlay,
            humanLog: { logRaw: vi.fn() }, loadRemoteFiles: vi.fn(async () => undefined) };
        await new Function(...Object.keys(deps), `${placeRemoteCode}; return (async () => { ${rearmCode} })();`)(...Object.values(deps));
        return bindSessionCryptOverlay.mock.calls[0];
    };
    expect(await run(nextcloudPlace)).toEqual([{ savedServerId: 'S' }, 'provider-overlay:rclone-crypt:S', 'rclone-crypt', `${nextcloudRoot}/Vault`]);
    // A provider with one spelling keeps the folder as it is.
    expect(await run(async (path) => path)).toEqual([{ savedServerId: 'S' }, 'provider-overlay:rclone-crypt:S', 'rclone-crypt', '/Vault']);
});

// A lock taken from the lit badge while the folder is being placed must not
// be undone by the binding: nothing is published before the folder is placed.
it('publishes a re-armed overlay only once its folder is placed', async () => {
    const rearmCode = (await transformWithOxc(block('          const rearm = await invoke<', '        } catch {'), 're-arm-order.ts')).code;
    let answer!: (path: string) => void;
    const placing = new Promise<string>((resolve) => { answer = resolve; });
    const invoke = vi.fn(async (cmd: string) => {
        if (cmd === 'provider_rearm_cached_crypt_overlay') return { scope: '/Vault', kind: 'rclone-crypt', guiOverlayEpoch: 5 };
        if (cmd === 'provider_place_path') return placing;
        if (cmd === 'provider_gui_overlay_epoch') return 5;
        throw new Error(`unexpected ${cmd}`);
    });
    const published: string[] = [];
    const note = (name: string) => vi.fn(() => { published.push(name); });
    const bind = note('bind');
    const deps = { invoke, savedId: 'S', placeRemotePath, cryptOverlaySentinel: (kind: string, owner: string) => `provider-overlay:${kind}:${owner}`,
        setAeroCryptVaultId: note('aero'), setRcloneCryptVaultId: note('rclone'), setCryptOverlayOwner: note('owner'), bindSessionCryptOverlay: bind,
        humanLog: { logRaw: vi.fn() }, loadRemoteFiles: vi.fn(async () => undefined) };
    const running = new Function(...Object.keys(deps), `${placeRemoteCode}; return (async () => { ${rearmCode} })();`)(...Object.values(deps));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(invoke).toHaveBeenCalledWith('provider_place_path', { path: '/Vault' });
    expect(published).toEqual([]);
    answer(`${nextcloudRoot}/Vault`);
    await running;
    expect(published).toEqual(['aero', 'rclone', 'owner', 'bind']);
    // The binding gets the folder as the placement resolved it, not the
    // short spelling the re-arm answered.
    expect(bind).toHaveBeenCalledWith({ savedServerId: 'S' }, expect.any(String), 'rclone-crypt', `${nextcloudRoot}/Vault`);
});

// A lock from the badge menu (offered while the badge is still dark), a
// disconnect or a tab switch while the folder is being placed moves the GUI
// target on. That decided the overlay: the re-arm publishes nothing.
it('publishes nothing when the target moved while the folder was placed', async () => {
    const rearmCode = (await transformWithOxc(block('          const rearm = await invoke<', '        } catch {'), 're-arm-lock.ts')).code;
    let answer!: (path: string) => void;
    const placing = new Promise<string>((resolve) => { answer = resolve; });
    let epoch = 5;
    const invoke = vi.fn(async (cmd: string) => {
        if (cmd === 'provider_rearm_cached_crypt_overlay') return { scope: '/Vault', kind: 'rclone-crypt', guiOverlayEpoch: 5 };
        if (cmd === 'provider_place_path') return placing;
        if (cmd === 'provider_gui_overlay_epoch') return epoch;
        throw new Error(`unexpected ${cmd}`);
    });
    const published: string[] = [];
    const note = (name: string) => vi.fn(() => { published.push(name); });
    const loadRemoteFiles = vi.fn(async () => undefined);
    const deps = { invoke, savedId: 'S', placeRemotePath, cryptOverlaySentinel: (kind: string, owner: string) => `provider-overlay:${kind}:${owner}`,
        setAeroCryptVaultId: note('aero'), setRcloneCryptVaultId: note('rclone'), setCryptOverlayOwner: note('owner'), bindSessionCryptOverlay: note('bind'),
        humanLog: { logRaw: note('log') }, loadRemoteFiles };
    const running = new Function(...Object.keys(deps), `${placeRemoteCode}; return (async () => { ${rearmCode} })();`)(...Object.values(deps));
    await new Promise((resolve) => setTimeout(resolve, 0));
    // The lock lands: the backend moves the target on.
    epoch = 6;
    answer(`${nextcloudRoot}/Vault`);
    await running;
    expect(published).toEqual([]);
    expect(loadRemoteFiles).not.toHaveBeenCalled();
});

// A hard lock while the re-arm is on its way wipes the cached key, so the
// re-arm misses: the re-derive must not unlock behind that lock. A miss with
// the target unmoved still re-derives (previous test).
it('does not re-derive after a cache miss when the target moved during the attempt', async () => {
    let epoch = 5;
    const invoke = vi.fn(async (cmd: string) => {
        if (cmd === 'provider_gui_overlay_epoch') return epoch;
        if (cmd === 'provider_rearm_cached_crypt_overlay') { epoch = 6; throw new Error('no cached overlay key for this connection'); }
        throw new Error(`unexpected ${cmd}`);
    });
    const getEnabledProfileOverlay = vi.fn(async () => ({ kind: 'rclone-crypt', anchor: '/home/u/docs' }));
    const openAdHocCryptUnlock = vi.fn();
    const setPendingOverlayUnlock = vi.fn();
    const deps = { sess: { savedServerId: 'S', cryptOverlayScope: '/home/u/docs' }, kind: 'rclone-crypt', currentRemotePath: '/home/u/docs',
        invoke, getEnabledProfileOverlay, isLoginRelativeScope, isOverlayOfProfile, quotaConnectionRef: { current: 3 }, openAdHocCryptUnlock, setPendingOverlayUnlock,
        overlayReloadedVaultRef: { current: 'x' } };
    new Function(...Object.keys(deps), `return (() => { ${reunlock} })();`)(...Object.values(deps));
    await vi.waitFor(() => expect(invoke.mock.calls.filter(([cmd]) => cmd === 'provider_gui_overlay_epoch')).toHaveLength(2));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(setPendingOverlayUnlock).not.toHaveBeenCalled();
    expect(openAdHocCryptUnlock).not.toHaveBeenCalled();
    expect(getEnabledProfileOverlay).not.toHaveBeenCalled();
});

it('answers the folder of an applied overlay in the spelling of the session', async () => {
    const applyCode = (await transformWithOxc(block('  const applyProviderCryptOverlay =', '  const positionWrappedProviderAtScope ='), 'apply.ts')).code;
    const run = async (place: (path: string) => Promise<string>) => {
        const invoke = vi.fn(async (cmd: string, args?: { path: string }) => {
            if (cmd === 'provider_apply_crypt_overlay') return { scope: '/Vault' };
            if (cmd === 'provider_place_path') return place(args!.path);
            throw new Error(`unexpected ${cmd}`);
        });
        const deps = { invoke, placeRemotePath, normCryptScope, assertOverlayActivationCurrent: () => undefined,
            notify: { warning: vi.fn() }, t: (s: string) => s, overlayWarningTitleKey: () => 'title', undecryptedEntriesNotice: vi.fn() };
        const apply = new Function(...Object.keys(deps), `${placeRemoteCode}; ${applyCode}; return applyProviderCryptOverlay;`)(...Object.values(deps));
        return apply({ kind: 'rclone-crypt', remoteScope: '/Vault', password: 'fixture' });
    };
    expect(await run(nextcloudPlace)).toBe(`${nextcloudRoot}/Vault`);
    expect(await run(async (path) => path)).toBe('/Vault');
});

it('opens the locked prompt at the binding folder under the login folder', async () => {
    expect(await promptScope('/home/u')).toEqual({ scope: '/home/u/docs', savedServerId: 'S' });
    expect(await promptScope(new Error('no session'))).toEqual({ scope: '~/docs', savedServerId: 'S' });
});

it('opens the locked prompt at the folder of an overlay the profile does not open', async () => {
    const openAdHocCryptUnlock = vi.fn();
    const getEnabledProfileOverlay = vi.fn();
    const deps = { getEnabledProfileOverlay, isLoginRelativeScope, overlayAnchor, setShowAeroCryptUnlock: vi.fn(), setShowRcloneCryptUnlock: vi.fn(), openAdHocCryptUnlock };
    const open = new Function(...Object.keys(deps), `${prompt}; return openLockedOverlayUnlockPrompt;`)(...Object.values(deps));
    await open({ savedServerId: 'S', kind: 'aerocrypt', adHocScope: '/enc' });
    expect(openAdHocCryptUnlock).toHaveBeenCalledExactlyOnceWith('aerocrypt', '/enc');
    expect(getEnabledProfileOverlay).not.toHaveBeenCalled();
});

it('re-derives the binding vault after a cache miss when it is the session one', async () => {
    const run = async (loginFolder: string | Error, sessionScope: string) => {
        const { invoke, getEnabledProfileOverlay } = overlayOf(loginFolder);
        let done!: () => void;
        const finished = new Promise<void>((resolve) => { done = resolve; });
        const openAdHocCryptUnlock = vi.fn(() => done());
        const setPendingOverlayUnlock = vi.fn(() => done());
        const deps = { sess: { savedServerId: 'S', cryptOverlayScope: sessionScope }, kind: 'rclone-crypt', currentRemotePath: '/home/u/docs',
            invoke, getEnabledProfileOverlay, isLoginRelativeScope, isOverlayOfProfile, quotaConnectionRef: { current: 3 }, openAdHocCryptUnlock, setPendingOverlayUnlock,
            overlayReloadedVaultRef: { current: 'x' }, overlayUnlockInPlaceRef: { current: null } };
        new Function(...Object.keys(deps), `return (() => { ${reunlock} })();`)(...Object.values(deps));
        await finished;
        return { reDerived: setPendingOverlayUnlock.mock.calls.length === 1, adHoc: openAdHocCryptUnlock.mock.calls[0] };
    };
    expect(await run('/home/u', '/home/u/docs')).toEqual({ reDerived: true, adHoc: undefined });
    // Another folder's vault, or a binding the session cannot place, goes back to the dialog.
    expect(await run('/home/u', '/home/u/other')).toEqual({ reDerived: false, adHoc: ['rclone-crypt', '/home/u/other'] });
    expect(await run(new Error('no session'), '/home/u/docs')).toEqual({ reDerived: false, adHoc: ['rclone-crypt', '/home/u/docs'] });
});

// The answer of the profile can come after a tab switch: the unlock, or the
// dialog, would open on the tab that has the page by then.
it.each(['/home/u/docs', '/home/u/other'])('opens nothing on the tab that took over during a cache miss (%s)', async (sessionScope) => {
    const quotaConnectionRef = { current: 3 };
    const { invoke } = overlayOf('/home/u');
    const asked = vi.fn();
    const deps = { sess: { savedServerId: 'S', cryptOverlayScope: sessionScope }, kind: 'rclone-crypt', currentRemotePath: '/home/u/docs',
        invoke, isOverlayOfProfile, quotaConnectionRef, openAdHocCryptUnlock: vi.fn(), setPendingOverlayUnlock: vi.fn(), overlayReloadedVaultRef: { current: 'x' },
        getEnabledProfileOverlay: async () => { quotaConnectionRef.current++; asked(); return { kind: 'rclone-crypt', anchor: '/home/u/docs' }; } };
    new Function(...Object.keys(deps), `return (() => { ${reunlock} })();`)(...Object.values(deps));
    await vi.waitFor(() => expect(asked).toHaveBeenCalledOnce());
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(deps.setPendingOverlayUnlock).not.toHaveBeenCalled();
    expect(deps.openAdHocCryptUnlock).not.toHaveBeenCalled();
});
