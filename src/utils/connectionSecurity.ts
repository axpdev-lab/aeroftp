// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { LockOpen, ShieldAlert, ShieldCheck, TriangleAlert, type LucideIcon } from 'lucide-react';
import { connectionManifest, connectionProtocol, getConnectionPreset } from '../providers/connectionManifest';
import { isSshProtocol } from '../types';
import { isLocalBridge } from './connectLogHost';
import { connectEndpoint, endpointUrl, isLoopbackName, s3ConnectUrl, type DestinationSource } from './legacyStartFolder';
import { connectTlsMode, loadedCertificateCheck, loadedOptionOn, presetOwnsProfileAddress } from './profileSecurity';

/**
 * What AeroFTP can say about the transport of one connection.
 * - `insecure`: a password, a key or a session token crosses the network in
 *   clear.
 * - `warning`: the files do and the password does not, or a check is off.
 * - `local`: not protected, and the transport itself keeps every byte on this
 *   computer, so the app neither warns nor names an encryption.
 */
export type ConnectionSecurity =
    | { level: 'local' }
    | {
        level: 'warning' | 'insecure';
        /** The text that explains the level, and the icon that goes with it. */
        titleKey: string;
        icon: LucideIcon;
    }
    | {
        level: 'secure';
        /** What encrypts it, `{protocol}` in the text of `titleKey`. */
        protocol: 'TLS' | 'HTTPS' | 'SSH' | 'E2EE';
        titleKey: string;
        icon: LucideIcon;
    };

/** Tokens that open no network connection of their own. */
const NO_TRANSPORT: ReadonlySet<string> = new Set(['aerocloud', 'mtp', 'local', 'aerovaultmount']);
/** Protocols that open an address with the scheme written in it. The others
 *  have a fixed HTTPS address, or upgrade it (GitLab). */
const URL_PROTOCOLS: ReadonlySet<string> = new Set(['webdav', 's3', 'swift', 'azure', 'immich', 'opendrive']);
/** Protocols whose backend reads `verify_cert`; a test compares them with the
 *  backends. */
export const CERT_OPTION_PROTOCOLS: ReadonlySet<string> = new Set(['ftp', 'ftps', 'webdav', 's3', 'swift', 'gitlab']);
/** The names of this computer for which the S3 client uses no proxy
 *  (`is_local_s3_endpoint` in Rust), as `URL` prints them. */
const S3_DIRECT_NAMES: ReadonlySet<string> = new Set(['localhost', '127.0.0.1', '[::1]']);

/** The addresses whose certificate the S3 client accepts unchecked, whatever
 *  the profile says (`is_local_s3_endpoint` in Rust; a test compares them). A
 *  `.local` name can be another computer. */
const S3_UNCHECKED_CERTIFICATE = /^(?:127\.0\.0\.1|\[::1\]|localhost|local\.s3\.filen\.io)$|\.(?:localhost|local)$/;

const secure = (protocol: 'TLS' | 'HTTPS' | 'SSH' | 'E2EE'): ConnectionSecurity =>
    ({ level: 'secure', protocol, titleKey: 'statusBar.secureConnectionTitle', icon: ShieldCheck });
const PASSWORD_IN_CLEAR: ConnectionSecurity =
    { level: 'insecure', titleKey: 'statusBar.insecureConnectionUnencrypted', icon: LockOpen };
const filesInClear = (titleKey: string): ConnectionSecurity => ({ level: 'warning', titleKey, icon: TriangleAlert });
const notEnforced = (titleKey: string): ConnectionSecurity => ({ level: 'warning', titleKey, icon: ShieldAlert });

/** The address the connection opens, by the rules its backend applies. */
const openedAddress = (token: string, source: DestinationSource): string => {
    const url = token === 'webdav' ? endpointUrl(connectEndpoint(source))
        : token === 's3' ? s3ConnectUrl(source)
            : source.server ?? source.host;
    return (url ?? '').trim();
};

/** The host name of `address`, as `URL` prints it. */
const hostNameOf = (address: string): string => {
    const authority = address.includes('://') ? address : `http://${address}`;
    // A bare IPv6 address (`::1`) is a host only between brackets.
    for (const url of [authority, `http://[${address}]`]) {
        try {
            return new URL(url).hostname;
        } catch { /* the next spelling */ }
    }
    return '';
};

/**
 * Whether the backend keeps the connection to `address` on this computer. An
 * address of this computer alone does not say so: most HTTP clients here
 * follow a redirect to another server, or send even a loopback address to the
 * system proxy.
 */
const staysOnThisComputer = (token: string, address: string, source: DestinationSource): boolean => {
    const bridge = isLocalBridge(address, source.port ?? 0);
    switch (token) {
        // No redirect is followed, and these names use no proxy.
        case 's3': return bridge || S3_DIRECT_NAMES.has(hostNameOf(address));
        // No redirect and no proxy; the data connection goes to the same
        // server unless the profile trusts the address that server names.
        case 'ftp':
        case 'ftps': return isLoopbackName(hostNameOf(address)) && !loadedOptionOn(source.options, 'trustPasvAddress');
        // Only the clients of the two bridges, Filen Desktop's and MEGAcmd's
        // on its loopback IP, use no proxy and refuse to leave them. The first
        // holds its own name to this computer, not the one of the S3 bridge.
        case 'webdav': return source.providerId === 'filen-desktop-webdav'
            ? bridge && hostNameOf(address) === 'local.webdav.filen.io'
            : (source.providerId === 'megacmd-webdav' || source.providerId === 'megacmd')
                && ['127.0.0.1', '[::1]'].includes(hostNameOf(address));
        default: return false;
    }
};

/** Whether S3 requests carry a session token, which travels as it is next to
 *  the signature: one typed in or a role's, else what the connection says of
 *  itself, else one saved in the vault. The first two are always sent, also
 *  from the form of a connection made without any; one of spaces only is not. */
export const sendsSessionToken = (source: DestinationSource): boolean => {
    const options = (source.options ?? {}) as Record<string, unknown>;
    return !loadedOptionOn(options, 'anonymous')
        && !!([options.sessionToken, options.session_token, options.roleArn, options.role_arn]
            .some(typed => typeof typed === 'string' && typed.trim() !== '')
            || (source.sendsSessionToken ?? source.hasStoredSessionToken));
};

/** Whether an Azure address or profile carries a SAS token: it travels in
 *  the URL of every request, where a signed request sends no key. */
const sendsSasToken = (address: string, options: Record<string, unknown>): boolean =>
    !!(options.sasToken || options.sas_token) || /[?&]sig=/i.test(address);

/** Whether a Swift catalog may send the token and the files over plain HTTP:
 *  the profile accepts it, or its preset states it (Blomp has no TLS there). */
const allowsCleartextStorage = (source: DestinationSource): boolean =>
    loadedOptionOn(source.options, 'allowCleartextStorage')
    || (!!source.providerId
        && getConnectionPreset(source.providerId)?.defaults.allowCleartextStorage === true
        && presetOwnsProfileAddress({ ...source, host: source.server ?? source.host }));

/**
 * How the connection `source` opens is protected, for the status bar, the
 * server cards and the connection form. Undefined when there is nothing to
 * say: an unknown protocol, or one with no network connection.
 * Files in clear come with the advice to turn on a crypt overlay, unless
 * `overlayOn` says that one encrypts them, in the folder that is open.
 */
export function connectionSecurity(source: DestinationSource, overlayOn = false): ConnectionSecurity | undefined {
    const written = source.protocol?.trim().toLowerCase();
    const token = written ? connectionProtocol(written)?.token : undefined;
    if (!written || !token || NO_TRANSPORT.has(token)) return undefined;
    if (isSshProtocol(token)) return secure('SSH');
    if (token === 'filen' || token === 'mega') return secure('E2EE');
    // AeroShare speaks QUIC, which is TLS 1.3.
    if (token === 'peer') return secure('TLS');

    const options: Record<string, unknown> = { ...connectionManifest.aliases[written]?.options, ...source.options };
    const target = { ...source, options };
    const address = openedAddress(token, target);
    const answer = linkSecurity(token, address, target);
    const link: ConnectionSecurity = answer.level !== 'secure' && staysOnThisComputer(token, address, target)
        ? { level: 'local' }
        : answer;
    // Swift's storage has an address of its own, given by the login.
    const shown = token === 'swift' && link.level !== 'insecure' && allowsCleartextStorage(target)
        ? filesInClear('settings.importSecurityCleartextStorage')
        : link;
    return !overlayOn && 'icon' in shown && shown.icon === TriangleAlert
        ? { ...shown, titleKey: 'statusBar.filesInClear' }
        : shown;
}

/** How the link to `address` is protected, wherever it is. */
function linkSecurity(token: string, address: string, source: DestinationSource): ConnectionSecurity {
    const options = (source.options ?? {}) as Record<string, unknown>;
    const ftp = token === 'ftp' || token === 'ftps';
    if (ftp) {
        const mode = connectTlsMode(token, options);
        if (mode === 'none') return PASSWORD_IN_CLEAR;
        if (mode === 'explicit_if_available') return notEnforced('protocol.encryptionExplicitIfAvailable');
    } else if (URL_PROTOCOLS.has(token) && /^http:\/\//i.test(address)) {
        // S3 and Azure sign their requests: no password crosses the network.
        const signed = (token === 's3' && !sendsSessionToken(source)) || (token === 'azure' && !sendsSasToken(address, options));
        return signed ? filesInClear('settings.importSecurityPlainHttp') : PASSWORD_IN_CLEAR;
    }
    if ((CERT_OPTION_PROTOCOLS.has(token) && !loadedCertificateCheck(options))
        || (token === 's3' && S3_UNCHECKED_CERTIFICATE.test(hostNameOf(address)))) {
        return notEnforced('statusBar.insecureConnectionTitle');
    }
    return secure(ftp ? 'TLS' : 'HTTPS');
}
