// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { describe, expect, it } from 'vitest';
import { JSDOM } from 'jsdom';
const read = (path: string) => readFileSync(path, 'utf8');
const fsExists = (path: string) => existsSync(path);
const parseXml = (xml: string) => new JSDOM(xml, { contentType: 'text/xml' }).window.document;
const catalog = JSON.parse(read('src-tauri/installer/association-registry.json')) as {
  owned: { extension: string; progid: string; mime: string; aliases: string[] }[];
  archives: string[];
  values: { group: string; key: string; name: string; value: string }[];
};
describe('Windows installer / Settings registration contract', () => {
  it('requires upstream template review when Tauri CLI changes', () => {
    const pin = JSON.parse(read('src-tauri/installer/TEMPLATE-UPSTREAM.json'));
    const lock = JSON.parse(read('package-lock.json'));
    expect(pin.tauriCliVersion).toBe(lock.packages['node_modules/@tauri-apps/cli'].version);
  });
  it('ships generated NSIS and MSI registrations from the same catalog as the backend', () => {
    expect(() => execFileSync(process.execPath, ['scripts/generate-windows-associations.mjs', '--check'], { stdio: 'pipe' })).not.toThrow();
    expect(read('src-tauri/src/file_associations_windows.rs')).toContain('include_str!("../installer/association-registry.json")');
  });
  it('covers every catalog value exactly once and shares common values across either MSI choice', () => {
    const xml = new JSDOM(read('src-tauri/installer/associations.wxs'), { contentType: 'text/xml' }).window.document;
    const components = Array.from(xml.querySelectorAll('Component'));
    const values = components.flatMap(component => Array.from(component.querySelectorAll('RegistryValue')));
    for (const value of catalog.values) {
      const matches = values.filter(node => node.getAttribute('Key') === value.key && (node.getAttribute('Name') || '') === value.name);
      expect(matches).toHaveLength(1);
    }
    for (const [owned, archives] of [[false, false], [true, false], [false, true], [true, true]]) {
      const enabled = new Set([
        ...(owned ? ['AeroFTPOwnedAssociations'] : []),
        ...(archives ? ['AeroFTPArchiveAssociations'] : []),
      ]);
      const refs = new Set(Array.from(xml.querySelectorAll('Feature')).filter(feature => enabled.has(feature.getAttribute('Id')!))
        .flatMap(feature => Array.from(feature.querySelectorAll('ComponentRef')).map(ref => ref.getAttribute('Id'))));
      const active = components.filter(component => refs.has(component.getAttribute('Id'))).flatMap(component => Array.from(component.querySelectorAll('RegistryValue')));
      for (const value of catalog.values) {
        const expected = value.group === 'owned' ? owned : value.group === 'archives' ? archives : owned || archives;
        expect(active.some(node => node.getAttribute('Key') === value.key && (node.getAttribute('Name') || '') === value.name)).toBe(expected);
      }
    }
  });
  it('leaves MSI opt-out features published and selectable for later maintenance', () => {
    const xml = new JSDOM(read('src-tauri/installer/associations.wxs'), { contentType: 'text/xml' }).window.document;
    for (const feature of xml.querySelectorAll('Feature')) {
      expect(feature.getAttribute('Absent')).toBe('allow');
      expect(feature.getAttribute('Level')).toBe('1');
      const condition = feature.querySelector('Condition')!;
      expect(condition.getAttribute('Level')).toBe('2');
      expect(condition.textContent).toBe('AEROFTP_NOASSOC = "1"');
    }
  });
  it('ships the MSIX file type associations from the same catalog (Microsoft Store package)', () => {
    const frag = read('src-tauri/msix/associations-generated.xml');
    const doc = new JSDOM(
      `<root xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10" xmlns:desktop2="http://schemas.microsoft.com/appx/manifest/desktop/windows10/2">${frag}</root>`,
      { contentType: 'text/xml' },
    ).window.document;
    const assocs = Array.from(doc.getElementsByTagNameNS('*', 'FileTypeAssociation'));
    // uap:FileType carries the extension as text, ContentType is the MIME
    const files = assocs.flatMap(a => Array.from(a.getElementsByTagNameNS('*', 'FileType')).map(f => f.textContent!.trim()));
    const expected = [...catalog.owned.map(o => '.' + o.extension), ...catalog.archives.map(e => '.' + e)];
    expect([...files].sort()).toEqual([...expected].sort());
    for (const o of catalog.owned) {
      const assoc = assocs.find(a => a.getAttribute('Name') === o.progid.toLowerCase());
      expect(assoc, `MSIX association for ${o.progid}`).toBeTruthy();
      expect(assoc!.getAttribute('Name')).toBe(assoc!.getAttribute('Name')!.toLowerCase());
      const fileType = assoc!.getElementsByTagNameNS('*', 'FileType')[0];
      expect(fileType.getAttribute('ContentType')).toBe(o.mime);
      const logo = assoc!.getElementsByTagNameNS('*', 'Logo')[0].textContent!;
      const png = `src-tauri/msix/${logo.replace(/\\/g, '/')}`;
      expect(logo.replace(/\\/g, '/')).toBe(`Assets/mimetypes/${o.mime.replace(/\//g, '-')}-256.png`);
      expect(fsExists(png), `logo asset exists: ${png}`).toBe(true);
    }
    const archive = assocs.find(a => a.getAttribute('Name') === 'aeroftp.archive')!;
    expect(archive.getElementsByTagNameNS('*', 'FileType')).toHaveLength(catalog.archives.length);
    // archives: Open With only, guaranteed by the schema attribute, never a
    // silent default takeover; the owned AeroFTP types keep it absent
    expect(archive.getAttributeNS('http://schemas.microsoft.com/appx/manifest/desktop/windows10/2', 'AllowSilentDefaultTakeOver')).toBe('true');
    for (const o of catalog.owned) {
      const assoc = assocs.find(a => a.getAttribute('Name') === o.progid.toLowerCase())!;
      expect(assoc.getAttributeNS('http://schemas.microsoft.com/appx/manifest/desktop/windows10/2', 'AllowSilentDefaultTakeOver')).toBeNull();
    }
    for (const assoc of assocs) {
      const parent = assoc.parentNode as Element;
      expect(parent.localName).toBe('Extension');
      expect(parent.getAttribute('Category')).toBe('windows.fileTypeAssociation');
    }
    // the manifest template pulls the generated fragment in at pack time;
    // parse the RENDERED manifest (what makeappx validates) for the
    // application-structure assertions below
    const template = read('src-tauri/msix/AppxManifest.xml.in');
    expect(template).toContain('{{ASSOCIATIONS}}');
    const tdoc = parseXml(template.replace('{{VERSION}}', '0.0.0.0').replace('{{ASSOCIATIONS}}', frag));
    const apps = Array.from(tdoc.getElementsByTagNameNS('*', 'Application'));
    const extsOf = (app: Element) => Array.from(app.getElementsByTagNameNS('*', 'Extension'));
    // makeappx rejects a second windows.appExecutionAlias in the same
    // Application (0x80080204), so each alias gets its own hidden Application
    // and the alias must equal that Application's own Executable
    for (const app of apps) {
      const aliasExts = extsOf(app).filter(e => e.getAttribute('Category') === 'windows.appExecutionAlias');
      expect(aliasExts.length).toBeLessThanOrEqual(1);
    }
    const aliasExts = apps.flatMap(app => extsOf(app)
      .filter(e => e.getAttribute('Category') === 'windows.appExecutionAlias')
      .map(ext => ({ app, ext })));
    expect(aliasExts.map(({ ext }) => {
      const aliases = Array.from(ext.getElementsByTagNameNS('*', 'ExecutionAlias')).map(a => a.getAttribute('Alias'));
      expect(aliases).toHaveLength(1);
      return aliases[0];
    }).sort()).toEqual(['aeroftp-cli.exe', 'aftp.exe'].sort());
    for (const { app, ext } of aliasExts) {
      const aliases = Array.from(ext.getElementsByTagNameNS('*', 'ExecutionAlias')).map(a => a.getAttribute('Alias'));
      expect(aliases).toEqual([app.getAttribute('Executable')]);
      expect(app.getAttribute('EntryPoint')).toBe('Windows.FullTrustApplication');
      // hidden from Start and search: the CLI entries never join the app list
      const ve = app.getElementsByTagNameNS('*', 'VisualElements')[0];
      expect(ve.getAttribute('AppListEntry')).toBe('none');
      // associations and the startup task belong to the GUI app only
      const cats = extsOf(app).map(e => e.getAttribute('Category'));
      expect(cats).not.toContain('windows.fileTypeAssociation');
      expect(cats).not.toContain('windows.startupTask');
    }
    // the GUI app keeps the executable, every association and the startup task
    const gui = apps.find(a => a.getAttribute('Id') === 'AeroFTP')!;
    expect(gui).toBeTruthy();
    expect(gui.getAttribute('Executable')).toBe('AeroFTP.exe');
    expect(gui.getAttribute('EntryPoint')).toBe('Windows.FullTrustApplication');
    const guiCats = extsOf(gui).map(e => e.getAttribute('Category'));
    expect(guiCats.filter(c => c === 'windows.fileTypeAssociation')).toHaveLength(assocs.length);
    expect(guiCats).not.toContain('windows.appExecutionAlias');
    // startup task in the documented desktop form, no Arguments before uap11
    const task = gui.getElementsByTagNameNS('http://schemas.microsoft.com/appx/manifest/desktop/windows10', 'StartupTask')[0];
    expect(task.getAttribute('TaskId')).toBe('AeroFTPStartup');
    expect(task.getAttribute('Enabled')).toBe('false');
    expect(task.getAttribute('Arguments')).toBeNull();
  });
  it('keeps every persistent AppData root out of MSIX write virtualization (data survives uninstall)', () => {
    const template = read('src-tauri/msix/AppxManifest.xml.in');
    const doc = parseXml(template.replace('{{VERSION}}', '0.0.0.0').replace('{{ASSOCIATIONS}}', ''));
    const pkg = doc.documentElement;
    const VIRT = 'http://schemas.microsoft.com/appx/manifest/virtualization/windows10';
    const DESKTOP6 = 'http://schemas.microsoft.com/appx/manifest/desktop/windows10/6';
    const RESCAP = 'http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities';
    // older builds must be able to skip the elements they do not know
    const ignorable = (pkg.getAttribute('IgnorableNamespaces') ?? '').split(/\s+/);
    expect(pkg.lookupPrefix(VIRT)).toBe('virtualization');
    expect(pkg.lookupPrefix(DESKTOP6)).toBe('desktop6');
    expect(ignorable).toEqual(expect.arrayContaining(['virtualization', 'desktop6', 'rescap']));
    // both declarations live in Properties, as the schema requires
    const props = pkg.getElementsByTagNameNS('*', 'Properties')[0];
    const desktop6 = props.getElementsByTagNameNS(DESKTOP6, 'FileSystemWriteVirtualization');
    expect(desktop6).toHaveLength(1);
    expect(desktop6[0].textContent?.trim()).toBe('disabled');
    expect(props.getElementsByTagNameNS(VIRT, 'FileSystemWriteVirtualization')).toHaveLength(1);
    const excluded = Array.from(props.getElementsByTagNameNS(VIRT, 'ExcludedDirectory'))
      .map(e => e.textContent?.trim());
    // the folder names come from the code that writes them, never restated
    const portable = read('src-tauri/src/portable.rs');
    const constant = (name: string) => {
      const m = portable.match(new RegExp(`const ${name}: &str = "([^"]+)";`));
      expect(m, name).toBeTruthy();
      return m![1];
    };
    const dataLeaf = constant('AEROFTP_DATA_RELEASE_LEAF');
    const legacyId = constant('LEGACY_APP_IDENTIFIER');
    const currentId = constant('APP_IDENTIFIER');
    expect(JSON.parse(read('src-tauri/tauri.conf.json')).identifier).toBe(currentId);
    expect(excluded.sort()).toEqual([
      `$(KnownFolder:RoamingAppData)\\${dataLeaf}`,
      `$(KnownFolder:RoamingAppData)\\${legacyId}`,
      `$(KnownFolder:RoamingAppData)\\${currentId}`,
      `$(KnownFolder:LocalAppData)\\${legacyId}`,
    ].sort());
    // both declarations are inert without the restricted capability
    const rescaps = Array.from(pkg.getElementsByTagNameNS(RESCAP, 'Capability')).map(c => c.getAttribute('Name'));
    expect(rescaps).toContain('unvirtualizedResources');
    // 1903 is the first build that honors the desktop6 switch: an older
    // MinVersion would install where user data still dies with the package
    const minVersion = '10.0.18362.0';
    expect(pkg.getElementsByTagNameNS('*', 'TargetDeviceFamily')[0].getAttribute('MinVersion')).toBe(minVersion);
    expect(read('scripts/build-msix.ps1')).toContain(`$minVersion = '${minVersion}'`);
  });

  it('declares the desktop3 windows.cloudFiles extension on the GUI application (MSIX 1D)', () => {
    const template = read('src-tauri/msix/AppxManifest.xml.in');
    const doc = parseXml(template.replace('{{VERSION}}', '0.0.0.0').replace('{{ASSOCIATIONS}}', ''));
    const pkg = doc.documentElement;
    const DESKTOP3 = 'http://schemas.microsoft.com/appx/manifest/desktop/windows10/3';
    // older builds must be able to skip the elements they do not know
    expect(pkg.lookupPrefix(DESKTOP3)).toBe('desktop3');
    const ignorable = (pkg.getAttribute('IgnorableNamespaces') ?? '').split(/\s+/);
    expect(ignorable).toContain('desktop3');
    const apps = Array.from(doc.getElementsByTagNameNS('*', 'Application'));
    // the GUI application declares exactly one cloud files sync root
    const gui = apps.find(a => a.getAttribute('Id') === 'AeroFTP')!;
    expect(gui).toBeTruthy();
    const cloudExts = Array.from(gui.getElementsByTagNameNS(DESKTOP3, 'Extension'))
      .filter(e => e.getAttribute('Category') === 'windows.cloudFiles');
    expect(cloudExts).toHaveLength(1);
    const cloudFiles = Array.from(cloudExts[0].getElementsByTagNameNS(DESKTOP3, 'CloudFiles'));
    expect(cloudFiles).toHaveLength(1);
    expect(cloudFiles[0].getAttribute('IconResource')).toBe('Assets\\Square44x44Logo.png');
    expect(fsExists('src-tauri/msix/Assets/Square44x44Logo.png'), 'cloud files icon asset exists').toBe(true);
    // the hidden CLI applications never declare a cloud files sync root
    for (const id of ['AeroFTPCli', 'AeroFTPShort']) {
      const app = apps.find(a => a.getAttribute('Id') === id)!;
      expect(app, `application ${id}`).toBeTruthy();
      const categories = Array.from(app.getElementsByTagNameNS('*', 'Extension'))
        .map(e => e.getAttribute('Category'));
      expect(categories).not.toContain('windows.cloudFiles');
    }
  });

  it('ships every MSIX asset the build script requires, at its declared pixel size', () => {
    // mirrors $requiredAssets in scripts/build-msix.ps1, including the
    // unplated target-size variants the PRI index picks up by name
    const expected: Record<string, [number, number]> = {
      'StoreLogo.png': [50, 50],
      'StoreLogo.scale-200.png': [100, 100],
      'Square44x44Logo.png': [44, 44],
      'Square44x44Logo.scale-200.png': [88, 88],
      'Square150x150Logo.png': [150, 150],
      'Square150x150Logo.scale-200.png': [300, 300],
      'Square310x310Logo.png': [310, 310],
      'Square310x310Logo.scale-200.png': [620, 620],
      'Wide310x150Logo.png': [310, 150],
      'Wide310x150Logo.scale-200.png': [620, 300],
      'SplashScreen.png': [620, 300],
      'SplashScreen.scale-200.png': [1240, 600],
      'Square44x44Logo.targetsize-16.png': [16, 16],
      'Square44x44Logo.targetsize-24.png': [24, 24],
      'Square44x44Logo.targetsize-32.png': [32, 32],
      'Square44x44Logo.targetsize-48.png': [48, 48],
      'Square44x44Logo.targetsize-256.png': [256, 256],
      'Square44x44Logo.targetsize-16_altform-unplated.png': [16, 16],
      'Square44x44Logo.targetsize-24_altform-unplated.png': [24, 24],
      'Square44x44Logo.targetsize-32_altform-unplated.png': [32, 32],
      'Square44x44Logo.targetsize-48_altform-unplated.png': [48, 48],
      'Square44x44Logo.targetsize-256_altform-unplated.png': [256, 256],
    };
    for (const [name, [w, h]] of Object.entries(expected)) {
      const p = `src-tauri/msix/Assets/${name}`;
      expect(fsExists(p), `asset exists: ${p}`).toBe(true);
      const buf = readFileSync(p);
      expect(buf.subarray(0, 8).toString('hex'), `${name} is a PNG`).toBe('89504e470d0a1a0a');
      // PNG IHDR: width/height are big-endian uint32 at offsets 16 and 20
      expect([buf.readUInt32BE(16), buf.readUInt32BE(20)], `${name} is ${w}x${h}`).toEqual([w, h]);
    }
  });
  it('ships every association icon the manifest references, and the build script requires them', () => {
    // mirrors the mimetypes entries $requiredAssets gains in build-msix.ps1:
    // each FileTypeAssociation logo is Assets\mimetypes\<mime>-256.png
    const buildScript = read('scripts/build-msix.ps1');
    expect(buildScript).toContain("Get-ChildItem (Join-Path $icons 'mimetypes') -Filter 'application-x-*-256.png'");
    const iconDir = 'src-tauri/icons/mimetypes';
    const names = readdirSync(iconDir).filter(n => /^application-x-.*-256\.png$/.test(n));
    expect(names.length).toBeGreaterThan(0);
    for (const name of names) {
      const p = `src-tauri/msix/Assets/mimetypes/${name}`;
      expect(fsExists(p), `association icon exists: ${p}`).toBe(true);
    }
  });
  it('routes every ImageMagick call in build-msix.ps1 through the $LASTEXITCODE check', () => {
    const buildScript = read('scripts/build-msix.ps1');
    const helper = buildScript.match(/function Invoke-Magick[\s\S]*?\n}/);
    expect(helper, 'Invoke-Magick helper exists').toBeTruthy();
    expect(helper![0]).toContain('$LASTEXITCODE -ne 0');
    expect(helper![0]).toContain('throw');
    // no bare magick invocation may survive outside the helper body
    // (case-insensitive: PowerShell is case-insensitive too)
    const withoutHelper = buildScript.replace(helper![0], '');
    const bare = withoutHelper.split('\n').filter(l => /&\s*\$magick\b/i.test(l));
    expect(bare).toEqual([]);
  });
  // The behavioral check of Invoke-Magick (child exit code -> throw) needs
  // pwsh to execute the helper, so it lives in the dedicated packaging check
  // scripts/check-msix-packaging.mjs and must not gate this Node suite.
  it('covers every bundled AeroFTP type and never sets an extension default', () => {
    const config = JSON.parse(read('src-tauri/tauri.conf.json'));
    expect(catalog.owned.map(t => t.extension).sort()).toEqual(config.bundle.fileAssociations.flatMap((item: { ext: string[] }) => item.ext).sort());
    const identities = new Set<string>();
    for (const item of catalog.values) {
      expect(['owned', 'archives', 'common']).toContain(item.group);
      expect(item.key).not.toMatch(/UserChoice/);
      expect(item.key.startsWith('Software\\')).toBe(true);
      expect(item.name !== '' || !/^Software\\Classes\\\.[^\\]+$/.test(item.key)).toBe(true);
      const identity = `${item.key.toLowerCase()}\0${item.name.toLowerCase()}`;
      expect(identities.has(identity)).toBe(false); identities.add(identity);
    }
  });
  it('retains every old NSIS and MSI ProgID so existing default choices keep opening', () => {
    for (const item of catalog.owned) {
      const ids = [item.progid, ...item.aliases].map(id => id.toLowerCase());
      expect(ids).toContain(item.extension.toLowerCase());
      expect(ids).toContain(`aeroftp.${item.extension}`.toLowerCase());
      for (const id of ids) {
        expect(catalog.values.some(value => value.group === 'owned' && value.key.toLowerCase() === `software\\classes\\${id}\\shell\\open\\command` && value.value === '"@EXE@" "%1"')).toBe(true);
      }
    }
  });
  it('keeps the application and CLI binaries in the mandatory MSI feature', () => {
    const mandatory = read('src-tauri/installer/main.wxs').split('Id="MainProgram"')[1].split('<Feature Id="ShortcutsFeature"')[0];
    expect(mandatory).toContain('<ComponentRef Id="Path"/>');
    expect(mandatory).toContain('<ComponentRef Id="{{ bin.id }}"/>');
    expect(read('src-tauri/installer/main.wxs')).toContain('Property="ARPINSTALLLOCATION" Value="[INSTALLDIR]"');
    expect(read('src-tauri/src/file_associations_windows.rs')).toContain('cmd.raw_arg(directory_property)');
    expect(read('src-tauri/installer/main.wxs')).toContain('NOT INSTALLDIR AND AEROFTP_PREVINSTALLDIR');
  });
  it('gives both installers real choices rather than retaining automatic default registrations', () => {
    const config = JSON.parse(read('src-tauri/tauri.conf.json'));
    expect(config.bundle.windows.nsis.template).toBe('installer/installer.nsi');
    expect(config.bundle.windows.wix.template).toBe('installer/main.wxs');
    expect(config.bundle.windows.wix.featureRefs).toEqual(['AeroFTPOwnedAssociations', 'AeroFTPArchiveAssociations']);
    expect(read('src-tauri/installer/installer.nsi')).not.toContain('!insertmacro APP_ASSOCIATE ');
    expect(read('src-tauri/installer/installer.nsi')).not.toContain('!insertmacro APP_UNASSOCIATE ');
    expect(read('src-tauri/installer/main.wxs')).not.toContain('{{#each file_associations');
    expect(read('src-tauri/installer/main.wxs')).toContain('WixUI_FeatureTree');
  });
  it('makes No the default answer wherever the setup exe uninstaller deletes data that cannot be rebuilt', () => {
    const hooks = read('src-tauri/installer/hooks.nsh').replace(/\\\r?\n/g, ' ');
    // Each question with what its Yes runs, up to the next label.
    const questions = [...hooks.matchAll(/^\s*MessageBox (\S+) .*? IDYES (\w+)/gm)].map(([, flags, yes]) => ({
      flags: flags.split('|'),
      deletesUserData: /RMDir \/r "\$APPDATA\\/.test(hooks.split(new RegExp(`^\\s*${yes}:`, 'm'))[1]?.split(/^\s*\w+:/m)[0] ?? ''),
    }));
    expect(questions).toHaveLength(4);
    expect(questions.map(question => question.deletesUserData)).toEqual([true, true, true, false]);
    for (const question of questions) {
      expect(question.flags.includes('MB_DEFBUTTON2')).toBe(question.deletesUserData);
    }
  });
});
