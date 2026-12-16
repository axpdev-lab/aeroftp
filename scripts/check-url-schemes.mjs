// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Parity gate for the URL scheme catalog. One list,
// src-tauri/installer/url-schemes.json, has to reach every packaging surface:
// the Linux desktop entries and their build-time rewrites, the macOS
// Info.plist, the NSIS and MSI registrations and the MSIX manifest fragment.
//
// The gate also proves that the generated files are current, that no surface
// registers a scheme default (only a candidate ProgID plus the app capability)
// and that nothing writes UserChoice.
//
// Run with: node scripts/check-url-schemes.mjs
//
// --write regenerates every derived artifact first (deterministic: the same
// inputs always produce the same bytes), then runs the same parity checks.
// CI runs without it, so a stale artifact fails instead of being rewritten.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';

if (process.argv.includes('--write')) {
  execFileSync(process.execPath, ['scripts/generate-windows-associations.mjs', '--write'], { stdio: 'inherit' });
}

// The catalog is the single source for the scheme list. Nothing below
// hardcodes a second copy of it, so every surface is checked against the
// same list the generator consumed.
const read = path => readFileSync(path, 'utf8');
const failures = [];
const pass = message => console.log(`PASS ${message}`);
const check = (ok, message) => {
  if (ok) pass(message);
  else {
    failures.push(message);
    console.error(`FAIL ${message}`);
  }
};

// ---- catalog ---------------------------------------------------------------
const catalogPath = 'src-tauri/installer/url-schemes.json';
let catalog = null;
try {
  catalog = JSON.parse(read(catalogPath));
} catch (error) {
  check(false, `${catalogPath} parses as JSON (${error.message})`);
}
check(Array.isArray(catalog), `${catalogPath} is a flat array`);
const schemes = Array.isArray(catalog) ? catalog : [];
check(
  schemes.length > 0 && schemes.every(scheme => typeof scheme === 'string' && /^[a-z][a-z0-9+.-]*$/.test(scheme)),
  `${catalogPath} holds only lowercase scheme tokens`,
);
check(new Set(schemes).size === schemes.length, `${catalogPath} has no duplicate schemes`);

// ---- generated files are current ------------------------------------------
try {
  execFileSync(process.execPath, ['scripts/generate-windows-associations.mjs', '--check'], { stdio: 'pipe' });
  pass('generated NSIS, WiX and MSIX URL registrations are current');
} catch (error) {
  const detail = String(error.stderr ?? error.message).trim().split('\n')[0];
  check(false, `generated URL registrations are stale or the generator failed (${detail})`);
}

// ---- Linux desktop entries ------------------------------------------------
const execLine = 'Exec=aeroftp --desktop-open %U';
const schemeMimes = schemes.map(scheme => `x-scheme-handler/${scheme};`);
const mimeLineHasEveryScheme = text => {
  const line = text.split('\n').find(candidate => candidate.startsWith('MimeType='));
  return Boolean(line) && schemeMimes.every(mime => line.includes(mime));
};
for (const path of ['app.aeroftp.AeroFTP.desktop', 'snap/gui/aeroftp.desktop']) {
  const text = read(path);
  check(text.split('\n').includes(execLine), `${path}: ${execLine}`);
  check(mimeLineHasEveryScheme(text), `${path}: MimeType lists every URL scheme`);
}
const snapcraft = read('snap/snapcraft.yaml');
const heredoc = snapcraft.match(/<< 'DESKTOP'\n([\s\S]*?)\n\s*DESKTOP\n/);
check(Boolean(heredoc), 'snap/snapcraft.yaml still generates one desktop entry');
if (heredoc) {
  const entry = heredoc[1].split('\n').map(line => line.trimStart()).join('\n');
  check(entry.split('\n').includes(execLine), 'snap/snapcraft.yaml: embedded desktop entry uses the shell-open Exec');
  check(mimeLineHasEveryScheme(entry), 'snap/snapcraft.yaml: embedded desktop entry lists every URL scheme');
}

// ---- Linux build-time rewrites --------------------------------------------
const ubuntuExec = 'Exec=/usr/bin/aeroftp --desktop-open %U';
const appimageExec = 'Exec=aeroftp --desktop-open %U';
const requiredMimes = path => {
  const match = read(path).match(/REQUIRED_DESKTOP_MIMES="([^"]*)"/);
  return match ? match[1].split(/\s+/).filter(Boolean) : [];
};
const shellSchemeMimes = schemes.map(scheme => `x-scheme-handler/${scheme}`);
for (const path of ['src-tauri/scripts/deb-postinst.sh', 'src-tauri/scripts/patch-appimage-dispatch.sh']) {
  const mimes = requiredMimes(path);
  check(
    shellSchemeMimes.every(mime => mimes.includes(mime)),
    `${path}: REQUIRED_DESKTOP_MIMES lists every URL scheme`,
  );
}
check(read('src-tauri/scripts/deb-postinst.sh').includes(ubuntuExec), 'src-tauri/scripts/deb-postinst.sh rewrites Exec to the shell-open form');
check(read('src-tauri/scripts/patch-deb-dispatch.sh').includes(ubuntuExec), 'src-tauri/scripts/patch-deb-dispatch.sh rewrites Exec to the shell-open form');
check(read('src-tauri/scripts/patch-appimage-dispatch.sh').includes(appimageExec), 'src-tauri/scripts/patch-appimage-dispatch.sh rewrites Exec to the shell-open form');

// ---- macOS ---------------------------------------------------------------
const plist = read('src-tauri/Info.plist');
check(plist.includes('<key>CFBundleURLTypes</key>'), 'src-tauri/Info.plist declares CFBundleURLTypes');
check(/<key>CFBundleTypeRole<\/key>\s*<string>Viewer<\/string>/.test(plist), 'src-tauri/Info.plist registers the URL role as Viewer');
const plistSchemes = (() => {
  const match = plist.match(/<key>CFBundleURLSchemes<\/key>\s*<array>([\s\S]*?)<\/array>/);
  if (!match) return [];
  return [...match[1].matchAll(/<string>([^<]+)<\/string>/g)].map(item => item[1]);
})();
check(JSON.stringify(plistSchemes) === JSON.stringify(schemes), 'src-tauri/Info.plist lists every URL scheme in catalog order');

// ---- Windows: NSIS -------------------------------------------------------
const urlCapabilitiesKey = 'Software\\AeroFTP\\UrlCapabilities';
const urlAssociationsKey = `${urlCapabilitiesKey}\\URLAssociations`;
const urlNsis = read('src-tauri/installer/url-handlers-generated.nsh');
check(urlNsis.includes('Software\\Classes\\AeroFTP.Url'), 'NSIS registers the shared AeroFTP.Url ProgID');
check(urlNsis.includes('WriteRegStr HKCU "Software\\Classes\\AeroFTP.Url" "URL Protocol"'), 'NSIS marks AeroFTP.Url as a URL protocol in HKCU');
check(urlNsis.includes('--url-handler $\\"%1$\\"'), 'NSIS command is the quoted exe with --url-handler "%1"');
check(
  urlNsis.includes(`WriteRegStr HKCU "${urlCapabilitiesKey}" "ApplicationName" "AeroFTP Links"`),
  'NSIS sets ApplicationName AeroFTP Links on the dedicated UrlCapabilities key',
);
check(
  urlNsis.includes(`WriteRegStr HKCU "${urlCapabilitiesKey}" "ApplicationDescription" "Open remote file transfer links in AeroFTP."`),
  'NSIS sets ApplicationDescription on the dedicated UrlCapabilities key',
);
check(
  urlNsis.includes(`WriteRegStr HKCU "Software\\RegisteredApplications" "AeroFTP Links" "${urlCapabilitiesKey}"`),
  'NSIS registers AeroFTP Links in HKCU Software\\RegisteredApplications so URL handlers survive files being disabled',
);
check(
  schemes.every(scheme => urlNsis.includes(`WriteRegStr HKCU "${urlAssociationsKey}" "${scheme}" "AeroFTP.Url"`)),
  'NSIS declares every URL scheme as a named value of the one URLAssociations key',
);
check(
  schemes.every(scheme => !urlNsis.includes(`${urlAssociationsKey}\\${scheme}`)),
  'NSIS never writes a per-scheme URLAssociations subkey (negative test)',
);
check(
  !urlNsis.includes('Software\\AeroFTP\\Capabilities'),
  'NSIS does not use the shared file-association Capabilities key for URLs (negative test)',
);
check(
  schemes.every(scheme => !urlNsis.includes(`Software\\Classes\\${scheme}`)),
  'NSIS never touches a scheme key outside its own ProgID (no default takeover, negative test)',
);
check(!/WriteRegStr[^\n]*UserChoice/.test(urlNsis), 'NSIS writes no UserChoice');
{
  // Uninstall ownership: the command is read first, and another install's
  // command skips every removal; only then are values removed one by one.
  const unregister = urlNsis.slice(urlNsis.indexOf('!macro AeroFTPUnregister_urls'));
  const guard = unregister.indexOf('ReadRegStr $0 HKCU "Software\\Classes\\AeroFTP.Url\\shell\\open\\command" ""');
  const skip = unregister.indexOf('Goto _aeroftp_url_unregister_done');
  const firstDelete = unregister.indexOf('AeroFTPDeleteMatchingValue');
  const registered = urlNsis.match(/WriteRegStr HKCU "Software\\Classes\\AeroFTP\.Url\\shell\\open\\command" "" "([^\n]*)"\n/);
  check(guard >= 0 && skip > guard && firstDelete > skip, 'NSIS uninstall checks the command owner before removing any URL value');
  check(
    registered !== null && unregister.includes(`StrCmp $0 "${registered[1]}" _aeroftp_url_owned 0`),
    'NSIS uninstall owner check compares against the exact registered command',
  );
  check(unregister.includes('_aeroftp_url_unregister_done:'), 'NSIS uninstall skip label closes the macro');
}
const hooks = read('src-tauri/installer/hooks.nsh');
check(hooks.includes('!insertmacro AeroFTPRegister_urls'), 'NSIS install applies the URL handler registration');
check(hooks.includes('!insertmacro AeroFTPUnregister_urls'), 'NSIS full uninstall removes the URL handler registration');

// ---- Windows: MSI / WiX --------------------------------------------------
const mainWxs = read('src-tauri/installer/main.wxs');
const urlWxs = read('src-tauri/installer/url-handlers.wxs');
check(!mainWxs.includes('deep_link_protocols'), 'main.wxs has no dormant deep-link loop');
check(mainWxs.includes('<ComponentRef Id="AeroFTPUrlHandlers"/>'), 'the mandatory MSI feature references the URL handler component');
check(urlWxs.includes('<Component Id="AeroFTPUrlHandlers"'), 'url-handlers.wxs defines the URL handler component');
check(mainWxs.includes('InstallScope="perMachine"'), 'main.wxs installs per machine, so MSI URL handlers belong in HKLM');
check(urlWxs.includes('Root="HKLM"') && !urlWxs.includes('Root="HKCU"'), 'MSI URL handlers are per-machine in HKLM, never HKCU');
check(urlWxs.includes('--url-handler &quot;%1&quot;'), 'MSI command is the quoted exe with --url-handler "%1"');
check(
  urlWxs.includes(`Key="${urlCapabilitiesKey}" Name="ApplicationName" Type="string" Value="AeroFTP Links"`),
  'MSI sets ApplicationName AeroFTP Links on the dedicated UrlCapabilities key',
);
check(
  urlWxs.includes(`Key="${urlCapabilitiesKey}" Name="ApplicationDescription" Type="string" Value="Open remote file transfer links in AeroFTP."`),
  'MSI sets ApplicationDescription on the dedicated UrlCapabilities key',
);
check(
  urlWxs.includes(`Key="Software\\RegisteredApplications" Name="AeroFTP Links" Type="string" Value="${urlCapabilitiesKey}"`),
  'MSI registers AeroFTP Links in HKLM Software\\RegisteredApplications so URL handlers survive files being disabled',
);
check(
  schemes.every(scheme => urlWxs.includes(`Key="${urlAssociationsKey}" Name="${scheme}" Type="string" Value="AeroFTP.Url"`)),
  'MSI declares every URL scheme as a named value of the one URLAssociations key',
);
check(
  schemes.every(scheme => !urlWxs.includes(`${urlAssociationsKey}\\${scheme}`)),
  'MSI never writes a per-scheme URLAssociations subkey (negative test)',
);
check(
  !urlWxs.includes('Software\\AeroFTP\\Capabilities'),
  'MSI does not use the shared file-association Capabilities key for URLs (negative test)',
);
check(
  schemes.every(scheme => !urlWxs.includes(`Software\\Classes\\${scheme}`)),
  'MSI never touches a scheme key outside its own ProgID (no default takeover, negative test)',
);
check(!urlWxs.includes('UserChoice'), 'MSI writes no UserChoice');
const tauriConfig = JSON.parse(read('src-tauri/tauri.conf.json'));
check(
  (tauriConfig.bundle?.windows?.wix?.fragmentPaths ?? []).includes('installer/url-handlers.wxs'),
  'tauri.conf.json ships the WiX URL handler fragment',
);

// ---- Windows: portable capability (url_handlers.rs) ----------------------
const urlHandlersRs = read('src-tauri/src/url_handlers.rs');
check(
  urlHandlersRs.includes('const WINDOWS_PORTABLE_APP_NAME: &str = "AeroFTP Portable";'),
  'portable capability ApplicationName matches its RegisteredApplications value name AeroFTP Portable',
);
check(
  urlHandlersRs.includes('const WINDOWS_PORTABLE_APPLICATION_DESCRIPTION: &str =') &&
    urlHandlersRs.includes('"Open remote file transfer links in AeroFTP."'),
  'portable capability defines the same ApplicationDescription as the installed registration',
);
check(
  urlHandlersRs.includes('.set_value("ApplicationName", &WINDOWS_PORTABLE_APP_NAME)'),
  'portable registration writes ApplicationName from WINDOWS_PORTABLE_APP_NAME',
);
check(
  /\.set_value\(\s*"ApplicationDescription",\s*&WINDOWS_PORTABLE_APPLICATION_DESCRIPTION,?\s*\)/.test(urlHandlersRs),
  'portable registration writes ApplicationDescription from WINDOWS_PORTABLE_APPLICATION_DESCRIPTION',
);
check(
  urlHandlersRs.includes('Refusing to overwrite the foreign ApplicationDescription at {WINDOWS_PORTABLE_CAPABILITIES_KEY}'),
  'portable registration refuses to overwrite a foreign ApplicationDescription',
);

// ---- Windows: NSIS template loops ---------------------------------------
check(!read('src-tauri/installer/installer.nsi').includes('deep_link_protocols'), 'installer.nsi has no dormant deep-link loop');

// ---- Windows: MSIX -------------------------------------------------------
const msix = read('src-tauri/msix/associations-generated.xml');
check(
  schemes.every(scheme => msix.includes(`<uap3:Protocol Name="${scheme}" Parameters="--url-handler &quot;%1&quot;" />`)),
  'MSIX declares every URL scheme with uap3:Protocol Parameters',
);
check(
  schemes.every(scheme => msix.split(`<uap3:Protocol Name="${scheme}"`).length === 2),
  'MSIX declares each URL scheme once',
);
check(msix.includes('xmlns:uap3="http://schemas.microsoft.com/appx/manifest/uap/windows10/3"'), 'MSIX fragment declares the uap3 namespace it uses');
check(!msix.includes('UserChoice'), 'MSIX fragment writes no UserChoice');
const appxTemplate = read('src-tauri/msix/AppxManifest.xml.in');
check(/xmlns:uap3="http:\/\/schemas\.microsoft\.com\/appx\/manifest\/uap\/windows10\/3"/.test(appxTemplate), 'AppxManifest.xml.in declares the uap3 namespace');
check(/\bIgnorableNamespaces="[^"]*\buap3\b/.test(appxTemplate), 'AppxManifest.xml.in lists uap3 as ignorable');

if (failures.length > 0) {
  console.error(`\nURL scheme parity gate failed: ${failures.length} problem(s).`);
  process.exit(1);
}
console.log(`\nURL scheme parity gate passed for ${schemes.length} schemes across Linux, macOS, MSIX, MSI and NSIS.`);
