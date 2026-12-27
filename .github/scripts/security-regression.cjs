#!/usr/bin/env node

const fs = require('fs');
const path = require('path');

const ROOT = path.resolve(__dirname, '..', '..');

function read(relPath) {
  return fs.readFileSync(path.join(ROOT, relPath), 'utf8');
}

function assert(condition, message) {
  if (!condition) {
    throw new Error(message);
  }
}

function checkShellDenylist() {
  // v2.2.3: denylist moved from frontend (terminal_execute) to Rust backend (shell_execute)
  // T3 Gate 2 Area B: unified dispatcher routes shell_execute via
  // ai_core::system_tools::shell_execute, which delegates back to
  // ai_tools::shell_execute (single source of denylist truth).
  const rustFile = 'src-tauri/src/ai_tools.rs';
  const rustContent = read(rustFile);

  const requiredTokens = [
    'DENIED_COMMAND_PATTERNS',
    'pub async fn shell_execute(',
    '"Command blocked: potentially destructive system command"',
    '^\\s*rm\\s+(-[a-zA-Z]*)?.*\\s+/\\*?(\\s|$)',
    '^\\s*mkfs\\b',
    '^\\s*dd\\s+.*of=/dev/',
    '^\\s*shutdown\\b',
    '^\\s*reboot\\b',
    '^\\s*halt\\b',
    '^\\s*:\\(\\)\\s*\\{\\s*:\\|:\\s*&\\s*\\}\\s*;\\s*:',
  ];

  for (const token of requiredTokens) {
    assert(rustContent.includes(token), `shell denylist regression: missing token in ${rustFile}: ${token}`);
  }

  // T3 Gate 2 Area B: verify the unified dispatcher delegates to the legacy
  // helper (single denylist source) and validates working_dir before call.
  const systemToolsFile = 'src-tauri/src/ai_core/system_tools.rs';
  const systemToolsContent = read(systemToolsFile);
  assert(
    systemToolsContent.includes('crate::ai_tools::shell_execute('),
    `shell denylist regression: system_tools must delegate to ai_tools::shell_execute (single source of truth)`
  );
  assert(
    systemToolsContent.includes('validate_path(wd, "working_dir")'),
    `shell denylist regression: system_tools must validate working_dir against deny-list`
  );

  // Also verify frontend references shell_execute (not terminal_execute)
  const chatFile = 'src/components/DevTools/AIChat.tsx';
  const chatContent = read(chatFile);
  assert(chatContent.includes("toolCall.toolName === 'shell_execute'"), `shell denylist regression: AIChat.tsx should reference shell_execute`);

  // Self-test: verify regex patterns block known-bad commands
  const deniedPatterns = [
    /^\s*rm\s+(-[a-zA-Z]*)?.*\s+\/\*?(\s|$)/,
    /^\s*rm\s+(-[a-zA-Z]*f[a-zA-Z]*\s+)?-[a-zA-Z]*r.*\s+\/\*?(\s|$)/,
    /^\s*mkfs\b/,
    /^\s*dd\s+.*of=\/dev\//,
    /^\s*shutdown\b/,
    /^\s*reboot\b/,
    /^\s*halt\b/,
    /^\s*init\s+[06]\b/,
    /^\s*:\(\)\s*\{\s*:\|:\s*&\s*\}\s*;\s*:/,
    /^\s*>\s*\/dev\/sd[a-z]/,
    /^\s*chmod\s+(-[a-zA-Z]*\s+)?777\s+\//,
    /^\s*chown\s+.*\s+\/\s*$/,
  ];

  const knownBad = [
    'rm -rf /',
    'mkfs.ext4 /dev/sda1',
    'shutdown now',
    ':(){ :|:& };:',
  ];

  const knownSafe = [
    'ls -la',
    'pwd',
    'cat README.md',
    'npm run build',
  ];

  for (const cmd of knownBad) {
    assert(deniedPatterns.some((rx) => rx.test(cmd)), `shell denylist self-test failed: bad command not blocked: ${cmd}`);
  }

  for (const cmd of knownSafe) {
    assert(!deniedPatterns.some((rx) => rx.test(cmd)), `shell denylist self-test failed: safe command incorrectly blocked: ${cmd}`);
  }
}

function checkHostKeyFailClosed() {
  const sftpFile = 'src-tauri/src/providers/sftp.rs';
  const sshShellFile = 'src-tauri/src/ssh_shell.rs';
  const sftp = read(sftpFile);
  const sshShell = read(sshShellFile);

  const checks = [
    [sftp, sftpFile, 'Err(keys::Error::KeyChanged { line })'],
    [sftp, sftpFile, 'REJECTING connection'],
    [sftp, sftpFile, 'known_hosts verification error'],
    [sftp, sftpFile, 'Ok(false)'],
    // The terminal has no host-key check of its own: it dials through SFTP's
    // login and never asks it to trust an unknown host.
    [sshShell, sshShellFile, 'ssh_login_over('],
    [sshShell, sshShellFile, 'trust_unknown_hosts: false'],
  ];

  for (const [content, file, token] of checks) {
    assert(content.includes(token), `host-key fail-closed regression: missing token in ${file}: ${token}`);
  }
  for (const token of ['client::connect(&', 'client::connect(Arc::new(config)', 'trust_unknown_hosts: true']) {
    assert(!sshShell.includes(token), `host-key fail-closed regression: ${sshShellFile} must not contain: ${token}`);
  }
}

function checkOauthSettingsLeakGuard() {
  const settingsPanelFile = 'src/components/SettingsPanel.tsx';
  // The saved-server OAuth connect lives in the My Servers panel (the legacy
  // SavedServers.tsx that this check used to read was never mounted after
  // v3.3.0 and has been removed).
  const myServersFile = 'src/components/IntroHub/MyServersPanel.tsx';
  const settings = read(settingsPanelFile);
  const myServers = read(myServersFile);

  assert(
    settings.includes('localStorage.removeItem(OAUTH_SETTINGS_KEY);'),
    `oauth leak guard regression: expected legacy OAuth cleanup in ${settingsPanelFile}`
  );

  assert(
    myServers.includes('const credentialProvider = oauthCredentialProvider(server.protocol);') &&
      myServers.includes('getCredentialWithRetry(`oauth_${credentialProvider}_client_id`, 3, connectScope)') &&
      myServers.includes('getCredentialWithRetry(`oauth_${credentialProvider}_client_secret`, 3, connectScope)') &&
      myServers.includes('loadOAuthClientCredentials(server.protocol!, account => getCredentialWithRetry(account, 3, connectScope))'),
    `oauth leak guard regression: expected vault/keyring OAuth credential loading path in ${myServersFile}`
  );

  // SEC-P1-03: vault only, no localStorage fallback for OAuth client credentials.
  // Every `oauth_` key in the file must sit in a vault read, so a key built
  // into a variable and handed to localStorage elsewhere fails here too; and
  // a line that touches browser storage fails even if it also reads the vault.
  const strayOauthKeys = myServers
    .split('\n')
    .map((line, i) => ({ line, n: i + 1 }))
    .filter(({ line }) => line.includes('oauth_')
      && (/\b(localStorage|sessionStorage)\b/.test(line) || !/getCredentialWithRetry\(|'get_credential'/.test(line)));
  assert(
    strayOauthKeys.length === 0,
    `oauth leak guard regression: oauth_ key outside a vault read, or next to browser storage, in ${myServersFile} at line(s) ${strayOauthKeys.map((s) => s.n).join(', ')}`
  );

  // The shared modern/legacy resolver must remain vault-only too.
  const resolverFile = 'src/utils/oauthClientCredentials.ts';
  const resolver = read(resolverFile);
  assert(
    resolver.includes("import { getCredentialWithRetry } from './profileVaultSecrets';") &&
      resolver.includes('readCredential: (account: string) => Promise<string> = getCredentialWithRetry') &&
      !/\b(localStorage|sessionStorage)\b/.test(resolver),
    `oauth leak guard regression: shared OAuth resolver must read credentials only from the vault in ${resolverFile}`
  );
}

function checkSettingsVaultMigration() {
  const settingsPanelFile = 'src/components/SettingsPanel.tsx';
  const useSettingsFile = 'src/hooks/useSettings.ts';
  const appFile = 'src/App.tsx';

  const settingsPanel = read(settingsPanelFile);
  const useSettings = read(useSettingsFile);
  const app = read(appFile);

  assert(
    settingsPanel.includes("const SETTINGS_VAULT_KEY = 'app_settings';"),
    `settings vault migration regression: missing vault key declaration in ${settingsPanelFile}`
  );

  assert(
    settingsPanel.includes('await updateAppSettings(existing => mergeAppSettingsDraft(base, captured,') &&
    read('src/utils/appSettings.ts').includes("const store = async () => { await secureStore('app_settings', updated); removeLegacySettings(); };") &&
    read('src/utils/appSettings.ts').includes('if (scope) await scope.step(store);'),
    `settings vault migration regression: missing vault-backed settings save in ${settingsPanelFile}`
  );

  assert(
    !settingsPanel.includes('localStorage.setItem(SETTINGS_KEY'),
    `settings vault migration regression: plaintext settings write still present in ${settingsPanelFile}`
  );

  // The legacy migration stays pending until it succeeds and handles its own
  // rejection: the call is not awaited, so without the catch a failed vault
  // write would surface as an unhandled rejection.
  assert(
    useSettings.includes("secureGetWithFallback<Record<string, unknown>>(SETTINGS_VAULT_KEY, SETTINGS_KEY)") &&
      /migrateLegacySettings\(parsed\)\s*\.then\(\(\) => \{ migrationPending = false; \}\)\s*\.catch\(\(\) => \{\}\)/.test(useSettings),
    `settings vault migration regression: missing vault-first load/migration in ${useSettingsFile}`
  );

  // It writes only into a vault that holds no settings, and reads strictly (a
  // store that is not ready is a failure, never an absent key). The settings
  // live in the vault only: the app-settings writer leaves no plaintext copy
  // in WebView storage (docs/UNIVERSAL-VAULT.md), as 4.2.3 and 4.2.4 did.
  const appSettingsFile = 'src/utils/appSettings.ts';
  const appSettings = read(appSettingsFile);
  assert(
    /if \(await secureGetConfigStrict<Settings>\('app_settings'\)\) \{\s*removeLegacySettings\(\);\s*return;\s*\}\s*await updateAppSettings\(existing => existing \?\? found, undefined, true\);/.test(appSettings),
    `settings vault migration regression: the migration must write only into an empty vault, strictly, in ${appSettingsFile}`
  );
  assert(
    !appSettings.includes('localStorage.setItem('),
    `settings vault migration regression: plaintext settings write present in ${appSettingsFile}`
  );

  assert(
    app.includes("updateAppSettings(existing => ({ ...(existing || {}), lastLocalPath: path }))"),
    `settings vault migration regression: missing lastLocalPath vault write in ${appFile}`
  );
}

function checkPluginSandboxConstraints() {
  const file = 'src-tauri/src/plugins.rs';
  const content = read(file);

  const requiredTokens = [
    'SEC: Direct argv execution: no shell interpretation.',
    'Plugin command contains forbidden shell metacharacters',
    'let argv: Vec<&str> = command.split_whitespace().collect();',
    'if program.contains("..") || program.starts_with(\'/\')',
    '.current_dir(&plugin_dir)',
    '.args(&argv[1..])',
  ];

  for (const token of requiredTokens) {
    assert(content.includes(token), `plugin sandbox regression: missing token in ${file}: ${token}`);
  }
}

// RUSTSEC-2026-0620 is ignored by ID in src-tauri/.cargo/audit.toml: the advisory
// lists only >= 5.1.0 as patched, although 4.1.4 carries the fix. An ID ignore
// would also hide an affected copy coming back, so the lockfiles are checked by
// version here.
function lockedVersions(content, crate) {
  const versions = [];
  const re = /\[\[package\]\]\r?\nname = "([^"]+)"\r?\nversion = "([^"]+)"/g;
  let match;
  while ((match = re.exec(content)) !== null) {
    if (match[1] === crate) {
      versions.push(match[2]);
    }
  }
  return versions;
}

function isPatchedCurve25519(version) {
  const m = /^(\d+)\.(\d+)\.(\d+)(-.+)?$/.exec(version);
  if (!m || m[4]) {
    return false;
  }
  const [major, minor, patch] = [Number(m[1]), Number(m[2]), Number(m[3])];
  if (major === 4) {
    return minor > 1 || (minor === 1 && patch >= 4);
  }
  return major > 5 || (major === 5 && minor >= 1);
}

const CURVE25519_LOCKS = [
  { file: 'src-tauri/Cargo.lock', documented: [] },
  { file: 'src-tauri/peer-l0/Cargo.lock', documented: [] },
];

function checkCurve25519Lock(file, content, documented) {
  const versions = lockedVersions(content, 'curve25519-dalek');
  assert(versions.length > 0, `curve25519-dalek lock guard: no curve25519-dalek entry parsed in ${file}`);
  for (const version of versions) {
    assert(
      documented.includes(version) || isPatchedCurve25519(version),
      `curve25519-dalek lock guard: ${file} locks ${version}, affected by RUSTSEC-2026-0620 (patched in 4.1.4 and >= 5.1.0) and not one of the copies documented in src-tauri/.cargo/audit.toml (${documented.join(', ') || 'none'})`
    );
  }
}

function checkCurve25519LockGuard() {
  for (const { file, documented } of CURVE25519_LOCKS) {
    checkCurve25519Lock(file, read(file), documented);
  }
}

function checkGitConfigIsolation() {
  const codingGitFile = 'src-tauri/src/coding_git.rs';
  const contextIntelFile = 'src-tauri/src/context_intelligence.rs';
  const providerCmdsFile = 'src-tauri/src/provider_commands.rs';

  const codingGit = read(codingGitFile);
  const contextIntel = read(contextIntelFile);
  const providerCmds = read(providerCmdsFile);

  const requiredCodingGitTokens = [
    '.env("GIT_CONFIG_NOSYSTEM", "1")',
    '.env("GIT_CONFIG_GLOBAL", NULL_DEVICE)',
    '.env("GIT_NO_LAZY_FETCH", "1")',
    '.env("GIT_NO_REPLACE_OBJECTS", "1")',
    '.env("GIT_PROTOCOL_FROM_USER", "0")',
    '("core.fsmonitor", "false")',
    '("core.hooksPath", NULL_DEVICE)',
    '("log.showSignature", "false")',
    '("protocol.allow", "never")',
    '("protocol.ext.allow", "never")',
    '"--no-textconv"',
    '"--no-ext-diff"',
    '"--no-show-signature"',
    '"--ignore-submodules=dirty"',
    'if !repo_root.starts_with(&workspace_root)',
    'collect_dynamic_config_overrides',
    'has_intermediate_dotgit',
    'dotgit_resolves_to',
    'canonicalize_plain',
    'reject_disabled_filters_for_stage',
    'reject_outgoing_lfs_push_for_commit',
    'committed_tree_paths_match_lfs_filter',
    'run_effective_config_only_git_output',
    'reject_unsafe_repo_push_config',
    'redact_git_config_key',
    'sanitize_git_error_urls',
  ];

  for (const token of requiredCodingGitTokens) {
    assert(
      codingGit.includes(token),
      `git config isolation regression: missing token in ${codingGitFile}: ${token}`
    );
  }

  assert(
    contextIntel.includes('crate::coding_git::validate_git_context_root(') &&
      contextIntel.includes('crate::coding_git::run_isolated_git_output(') &&
      !contextIntel.includes('std::process::Command::new("git")'),
    `git config isolation regression: ${contextIntelFile} must use shared isolated git helpers`
  );

  assert(
    providerCmds.includes('crate::coding_git::run_isolated_git_output(') &&
      providerCmds.includes('crate::coding_git::validate_git_context_root(') &&
      providerCmds.includes('crate::coding_git::reject_unsafe_repo_push_config(') &&
      providerCmds.includes('crate::coding_git::reject_outgoing_lfs_push_for_commit(') &&
      providerCmds.includes('resolve_github_push_target(') &&
      providerCmds.includes('verify_confirmed_push_binding(') &&
      providerCmds.includes('validate_push_target_matches_upload_branch(') &&
      providerCmds.includes('validate_github_push_urls(') &&
      providerCmds.includes('dispatch_github_push(') &&
      providerCmds.includes('github_push_failure_message(') &&
      providerCmds.includes('fn test_push_failure_error_never_repeats_a_config_value') &&
      providerCmds.includes('fn test_push_failure_message_never_carries_stderr') &&
      providerCmds.includes('GIT_CONFIG_COUNT') &&
      providerCmds.includes('aeroftp-push-') &&
      codingGit.includes('fn redact_config_values(') &&
      /pub\(crate\) fn sanitize_git_stderr\([^\n]*\n(?:(?!\n\}\n)[\s\S])*?sanitize_git_error_urls\(/.test(codingGit) &&
      providerCmds.includes('^{{commit}}:refs/heads/') &&
      providerCmds.includes('&push_refspec') &&
      providerCmds.includes('push_url_matches_github_repo(') &&
      providerCmds.includes('"protocol.allow=never"') &&
      providerCmds.includes('"protocol.ext.allow=never"') &&
      providerCmds.includes('"--no-verify"') &&
      providerCmds.includes('"--no-signed"') &&
      providerCmds.includes('"--no-follow-tags"') &&
      providerCmds.includes('"--recurse-submodules=no"'),
    `git config isolation regression: ${providerCmdsFile} must isolate read-only git inspection and harden github_push_local`
  );
}

function run() {
  const checks = [
    ['curve25519-dalek lock guard (RUSTSEC-2026-0620)', checkCurve25519LockGuard],
    ['Shell denylist', checkShellDenylist],
    ['Host-key fail-closed', checkHostKeyFailClosed],
    ['OAuth/settings leak guard', checkOauthSettingsLeakGuard],
    ['Settings vault migration', checkSettingsVaultMigration],
    ['Plugin sandbox constraints', checkPluginSandboxConstraints],
    ['Git config isolation', checkGitConfigIsolation],
  ];

  console.log('=== Security Regression Suite (MVP) ===');
  for (const [name, fn] of checks) {
    fn();
    console.log(`✔ ${name}`);
  }
  console.log('All security regression checks passed.');
}

module.exports = { CURVE25519_LOCKS, checkCurve25519Lock };

if (require.main === module) {
  try {
    run();
  } catch (err) {
    console.error('✖ Security regression failed');
    console.error(err instanceof Error ? err.message : String(err));
    process.exit(1);
  }
}
