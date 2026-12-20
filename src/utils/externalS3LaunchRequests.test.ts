// The S3 requests an OS URL handler link produces, as the Rust side
// serializes them (`open_request::external_url`, the fixture is written and
// checked by its test), taken through the two frontend decisions they feed:
// the signing region of the connect and the reuse of a saved profile.
import { describe, expect, it } from 'vitest';
import type { OpenRequest, ServerProfile } from '../types';
import { resolveProfileS3Location } from '../providers/registry';
import { savedProfileMatchesLaunch } from './launchUrlProfile';
import cases from './externalS3LaunchRequests.fixture.json';

const request = (url: string): OpenRequest => {
  const found = (cases as Array<{ url: string; request: OpenRequest }>).find(c => c.url === url);
  if (!found) throw new Error(`no fixture case for ${url}`);
  return found.request;
};

const signingRegion = (req: OpenRequest) =>
  resolveProfileS3Location(req.providerId, req.options, req.server).signingRegion;

const awsProfile = (region: string): ServerProfile => ({
  id: 'aws', name: 'AWS', protocol: 's3', host: 's3.eu-west-1.amazonaws.com', port: 443, username: 'KEY',
  providerId: 'amazon-s3', options: { bucket: 'b1', region },
} as ServerProfile);

describe('external S3 link requests', () => {
  it('signs with the region the host names when the link gives none', () => {
    expect(signingRegion(request('s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1'))).toBe('eu-west-1');
    expect(signingRegion(request('s3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1'))).toBe('eu-central-2');
  });

  it('signs with an explicit region that agrees with the host, or picks one for the global host', () => {
    expect(signingRegion(request('s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-west-1'))).toBe('eu-west-1');
    expect(signingRegion(request('s3://KEY@s3.amazonaws.com/?bucket=b1&region=eu-central-1'))).toBe('eu-central-1');
  });

  it('keeps a contradicting region visible, so no saved profile is reused for it', () => {
    const conflict = request('s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-central-1');
    expect(conflict.options?.region).toBe('eu-central-1');
    expect(savedProfileMatchesLaunch(awsProfile('eu-west-1'), conflict)).toBe(false);
    // The same profile is reused for the links that do not contradict it.
    expect(savedProfileMatchesLaunch(awsProfile('eu-west-1'), request('s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1'))).toBe(true);
    expect(savedProfileMatchesLaunch(awsProfile('eu-west-1'), request('s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-west-1'))).toBe(true);
  });

  it('a regional Wasabi host contradicting its explicit region reuses no saved profile, the valid one still does', () => {
    const wasabiProfile = (region: string): ServerProfile => ({
      id: `wasabi-${region}`, name: 'Wasabi', protocol: 's3', host: 's3.eu-central-2.wasabisys.com', port: 443, username: 'KEY',
      providerId: 'wasabi', options: { bucket: 'b1', region },
    } as ServerProfile);
    // The second carries an importer's stale region: its host still wins.
    const saved = [wasabiProfile('eu-central-2'), wasabiProfile('us-east-1')];
    const conflict = request('s3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1&region=us-east-1');
    expect(conflict.options?.region).toBe('us-east-1');
    expect(saved.filter(p => savedProfileMatchesLaunch(p, conflict))).toEqual([]);
    const valid = request('s3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1');
    expect(saved.filter(p => savedProfileMatchesLaunch(p, valid)).map(p => p.id)).toEqual(['wasabi-eu-central-2', 'wasabi-us-east-1']);
  });
});
