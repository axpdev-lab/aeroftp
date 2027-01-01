<p align="center">
  <img src="https://github.com/axpdev-lab/aeroftp/raw/main/icons/aeroftp_banner.png" alt="AeroFTP - FTP-First. Multi-Protocol. AI-Powered. Privacy-Enhanced." width="100%">
</p>

# AeroFTP

_Last updated: 2026-12-28_

<p align="center">
  The modern FTP client that grew into a complete file management platform. Multi-protocol, 7 integrated product modules, 47 languages, one app.
</p>

<p align="center">
  <a href="https://aeroftp.app">Website</a> · <a href="https://docs.aeroftp.app">Documentation</a> · <a href="https://github.com/axpdev-lab/aeroftp/releases">Download</a>
</p>

<p align="center">
  <a href="https://github.com/axpdev-lab/aeroftp/releases"><img src="https://img.shields.io/github/v/release/axpdev-lab/aeroftp" alt="Release" /></a>
  <img src="https://img.shields.io/github/license/axpdev-lab/aeroftp" alt="License" />
  <a href="https://www.bestpractices.dev/projects/11994"><img src="https://www.bestpractices.dev/projects/11994/badge" alt="OpenSSF Best Practices" /></a>
  <a href="https://rust-reportcard.xuri.me/report/github.com/axpdev-lab/aeroftp"><img src="https://rust-reportcard.xuri.me/badge/github.com/axpdev-lab/aeroftp" alt="Rust Report Card" /></a>
  <a href="https://github.com/sponsors/axpnet"><img src="https://img.shields.io/badge/sponsor-EA4AAA?logo=githubsponsors&logoColor=white" alt="GitHub Sponsors" /></a>
</p>

<p align="center">
  <a href="https://aeroftp.app"><img src="docs/images/aeroftp-overview.webp" alt="AeroFTP demo: connecting to an FTP server, copying a site from FTP to S3, then comparing and syncing two folders with AeroSync" width="100%"></a>
</p>

---

## Platform Status

| Platform | &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;Status&nbsp;&nbsp;&nbsp;&nbsp;&nbsp; | Packages | Notes |
|----------|--------|----------|-------|
| **Linux** | <img src="https://img.shields.io/badge/Linux-stable-brightgreen?logo=linux&logoColor=black" alt="Linux: stable" /> | `.deb`, `.rpm`, `.snap`, `.AppImage`, AUR, Flatpak (FlatPark) | GNOME, KDE Plasma, XFCE, Hyprland, Sway, i3 (X11 & Wayland) |
| **Windows** | <img src="https://img.shields.io/badge/Windows-stable-brightgreen?logoColor=white" alt="Windows: stable" /> | `.msi`, `.exe`, `.zip` portable, winget | Fully tested, not Microsoft Store signed |
| **macOS (Intel & Apple Silicon)** | <img src="https://img.shields.io/badge/macOS-stable-brightgreen?logo=apple&logoColor=white" alt="macOS: stable" /> | `.dmg` (aarch64), `.dmg` (x64) | Not Apple code-signed, requires `xattr` workaround |

> [!WARNING]
> **macOS note:** The `.dmg` is not yet signed with an Apple Developer ID certificate. macOS Gatekeeper will block it. After installing, run: `sudo xattr -rd com.apple.quarantine /Applications/AeroFTP.app`

---

## FTP-First Design

AeroFTP is an FTP client first. Full encryption support with configurable TLS modes (Explicit TLS, Explicit TLS if available, and Implicit TLS). A failed explicit upgrade stops the connection. Certificate verification is configurable. Listings use MLSD/MLST when the server offers them (RFC 3659), and transfers can resume with REST/APPE. Any server address opens directly with **File > Connect to URL** (`Ctrl+L`), with scheme autocomplete and an optional Save to My Servers, or from the command line as a launch link (`sftp://`, `scp://`, `ftp://`, `ftps://`, `webdav://`, `s3://`). It then extends this foundation into a broad multi-protocol file management platform through seven integrated product modules - the **Aero Family**.

---

## Integrations

<h3 align="center">79 storage backends, 90 connection methods</h3>

<p align="center">
  <img src="https://img.shields.io/badge/support-multi--protocol-green" alt="Multi-protocol support" />
</p>

AeroFTP organizes integrations on three tiers. The figures below are generated into [`docs/PROVIDER-INVENTORY.json`](docs/PROVIDER-INVENTORY.json) from the catalog and the registry, and CI fails when they drift from the code:

1. **Transport protocols (8):** native wire-level support for FTP, FTPS, SFTP, SCP, WebDAV, S3, Azure Blob, OpenStack Swift. SCP reaches SSH servers without SFTP, including OpenWrt routers; SFTP profiles fall back to SCP on the same connection by default (see [SCP support and limits](docs/PROTOCOL-FEATURES.md#scp-ssh-servers-without-sftp)). Plus **portable devices over MTP / WPD** - attached phones, cameras and media players that the OS never assigns a drive letter, saved as profiles keyed to a stable device fingerprint (see [Portable devices](docs/PROTOCOL-FEATURES.md#portable-devices-mtp--wpd)).
2. **Native provider integrations (27):** dedicated OAuth2 / API key / SDK code paths per provider, so each one's specific features (sharing, native delta sync, server-side copy, large-file chunking, media-CDN transformations) are first-class instead of best-effort. Includes the dedicated **media services** tier (ImageKit, Uploadcare, Cloudinary, Immich, PixelUnion).
3. **Pre-configured presets (66):** the form arrives already filled in, server URL, port, base path and password-generation deep-link, for a named service on top of the protocols above (S3-compatible endpoints from MEGA S4 to FileLu S5 to MinIO, WebDAV-compatible servers including Nextcloud, TAB.DIGITAL, Felicloud, Seafile, InfiniCLOUD, etc.). A form with nothing pre-filled is not a preset: the two generic ones (Custom S3, WebDAV Server) exist precisely for when no preset applies.

<!-- BEGIN PROVIDERS-GRID -->

<!-- Generated from PROVIDER_GRID in src/components/providerCatalog.ts by `npm run gen:providers-table`. Do not edit by hand. -->
<table align="center">
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/google-drive"><img src="public/icons/providers/grid/Google_Drive.png" width="108" height="36" alt="Google Drive" /></a><br><sub>Google Drive</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/onedrive" title="Microsoft OneDrive"><img src="public/icons/providers/grid/onedrive.png" width="108" height="36" alt="OneDrive" /></a><br><sub>OneDrive</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/dropbox"><img src="public/icons/providers/grid/dropbox.png" width="108" height="36" alt="Dropbox" /></a><br><sub>Dropbox</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/mega"><img src="public/icons/providers/grid/mega.png" width="108" height="36" alt="MEGA" /></a><br><sub>MEGA</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/box"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/box.png"><img src="public/icons/providers/grid/box-light.png" width="108" height="36" alt="Box" /></picture></a><br><sub>Box</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/pcloud"><img src="public/icons/providers/grid/pcloud.png" width="108" height="36" alt="pCloud Drive" /></a><br><sub>pCloud Drive</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/filen"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/filen.png"><img src="public/icons/providers/grid/filen-light.png" width="108" height="36" alt="Filen" /></picture></a><br><sub>Filen</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/internxt"><img src="public/icons/providers/grid/internxt.png" width="108" height="36" alt="Internxt" /></a><br><sub>Internxt</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/proton-drive"><img src="public/icons/providers/grid/protondrive.png" width="108" height="36" alt="Proton Drive" /></a><br><sub>Proton Drive</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/zoho"><img src="public/icons/providers/grid/ZohoWorkDrive.png" width="108" height="36" alt="Zoho WorkDrive" /></a><br><sub>Zoho WorkDrive</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/koofr"><img src="public/icons/providers/grid/Koofr.png" width="108" height="36" alt="Koofr" /></a><br><sub>Koofr</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/twake"><img src="public/icons/providers/grid/twake.png" width="108" height="36" alt="Twake Drive" /></a><br><sub>Twake Drive</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/kdrive"><img src="public/icons/providers/grid/kdrive.png" width="108" height="36" alt="kDrive" /></a><br><sub>kDrive</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/jottacloud"><img src="public/icons/providers/grid/jottacloud.png" width="108" height="36" alt="Jottacloud" /></a><br><sub>Jottacloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/drime"><img src="public/icons/providers/grid/drime.png" width="108" height="36" alt="Drime" /></a><br><sub>Drime</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/filelu"><img src="public/icons/providers/grid/filelu.png" width="108" height="36" alt="FileLu" /></a><br><sub>FileLu</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/opendrive"><img src="public/icons/providers/grid/opendrive.png" width="108" height="36" alt="OpenDrive" /></a><br><sub>OpenDrive</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/yandex"><img src="public/icons/providers/grid/YandexDisk.png" width="108" height="36" alt="Yandex Disk" /></a><br><sub>Yandex Disk</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/4shared"><img src="public/icons/providers/grid/4shared.png" width="108" height="36" alt="4shared" /></a><br><sub>4shared</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/backblaze-b2"><img src="public/icons/providers/grid/backblaze.png" width="108" height="36" alt="Backblaze B2" /></a><br><sub>Backblaze B2</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/blomp"><img src="public/icons/providers/grid/blomp.png" width="108" height="36" alt="Blomp" /></a><br><sub>Blomp · <a href="https://www.blomp.com/apps/aeroftp/" title="AeroFTP on the Blomp website">guide</a></sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/aws-s3" title="Amazon Web Services (AWS)"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/Amazon_Web_Services.png"><img src="public/icons/providers/grid/Amazon_Web_Services-light.png" width="108" height="36" alt="AWS S3" /></picture></a><br><sub>AWS S3</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/google-cloud-storage"><img src="public/icons/providers/grid/googlecloud.png" width="108" height="36" alt="Google Cloud Storage" /></a><br><sub>Google Cloud Storage</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/protocols/azure" title="Microsoft Azure Blob"><img src="public/icons/providers/grid/azure.png" width="108" height="36" alt="Azure Blob" /></a><br><sub>Azure Blob</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/wasabi"><img src="public/icons/providers/grid/wasabi.png" width="108" height="36" alt="Wasabi" /></a><br><sub>Wasabi</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/cloudflare-r2"><img src="public/icons/providers/grid/cloudfare.png" width="108" height="36" alt="Cloudflare R2" /></a><br><sub>Cloudflare R2</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/digitalocean-spaces"><img src="public/icons/providers/grid/digitalocean.png" width="108" height="36" alt="DigitalOcean Spaces" /></a><br><sub>DigitalOcean Spaces</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/tencent-cloud-cos"><img src="public/icons/providers/grid/tencent.png" width="108" height="36" alt="Tencent COS" /></a><br><sub>Tencent COS</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/alibaba-cloud-oss"><img src="public/icons/providers/grid/alibabacloud.png" width="108" height="36" alt="Alibaba OSS" /></a><br><sub>Alibaba OSS</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/oracle-cloud"><img src="public/icons/providers/grid/oracle_cloud.png" width="108" height="36" alt="Oracle Cloud" /></a><br><sub>Oracle Cloud</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/storj"><img src="public/icons/providers/grid/storj.png" width="108" height="36" alt="Storj" /></a><br><sub>Storj · <a href="https://storj.dev/dcs/third-party-tools/aeroftp" title="AeroFTP on the Storj website">guide</a></sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/idrive-e2"><img src="public/icons/providers/grid/idrive_e2.png" width="108" height="36" alt="IDrive e2" /></a><br><sub>IDrive e2</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/filebase"><img src="public/icons/providers/grid/filebase.png" width="108" height="36" alt="Filebase" /></a><br><sub>Filebase</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/tigris"><img src="public/icons/providers/grid/tigris.png" width="108" height="36" alt="Tigris Data" /></a><br><sub>Tigris Data</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/fastly-object-storage"><img src="public/icons/providers/grid/fastly.png" width="108" height="36" alt="Fastly" /></a><br><sub>Fastly</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/neon"><img src="public/icons/providers/grid/neon.png" width="108" height="36" alt="Neon Object Storage" /></a><br><sub>Neon Object Storage</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/coritan"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/coritan-dark.png"><img src="public/icons/providers/grid/coritan.png" width="108" height="36" alt="Coritan" /></picture></a><br><sub>Coritan</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/dosya"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/dosya-dark.png"><img src="public/icons/providers/grid/dosya.png" width="108" height="36" alt="Dosya" /></picture></a><br><sub>Dosya</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/strg"><img src="public/icons/providers/grid/strg.png" width="108" height="36" alt="STRG" /></a><br><sub>STRG</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/telnyx"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/telnyx-dark.png"><img src="public/icons/providers/grid/telnyx.png" width="108" height="36" alt="Telnyx" /></picture></a><br><sub>Telnyx</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/edge-storage"><img src="public/icons/providers/grid/edge-storage.png" width="108" height="36" alt="Edge Storage" /></a><br><sub>Edge Storage</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/altare"><img src="public/icons/providers/grid/altare.png" width="108" height="36" alt="Altare" /></a><br><sub>Altare</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/scaleway"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/scaleway-dark.png"><img src="public/icons/providers/grid/scaleway.png" width="108" height="36" alt="Scaleway" /></picture></a><br><sub>Scaleway</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/linode-object-storage"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/linode-object-storage-dark.png"><img src="public/icons/providers/grid/linode-object-storage.png" width="108" height="36" alt="Akamai Cloud" /></picture></a><br><sub>Akamai Cloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/minio"><img src="public/icons/providers/grid/minio.png" width="108" height="36" alt="MinIO" /></a><br><sub>MinIO</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/protocols/swift"><img src="public/icons/providers/grid/openstack-swift.svg" width="108" height="36" alt="OpenStack Swift" /></a><br><sub>OpenStack Swift</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/yandex-object-storage"><img src="public/icons/providers/grid/yandexcloud.png" width="108" height="36" alt="Yandex Object Storage" /></a><br><sub>Yandex Object Storage</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/s3drive"><img src="public/icons/providers/grid/s3drive.png" width="108" height="36" alt="S3Drive" /></a><br><sub>S3Drive</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/quotaless"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/quotaless.png"><img src="public/icons/providers/grid/quotaless-light.png" width="108" height="36" alt="Quotaless" /></picture></a><br><sub>Quotaless</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/ibm-cloud-object-storage" title="IBM Cloud Object Storage"><img src="public/icons/providers/grid/ibm-cloud.png" width="108" height="36" alt="IBM COS" /></a><br><sub>IBM COS</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/nextcloud"><img src="public/icons/providers/grid/nextcloud.png" width="108" height="36" alt="Nextcloud" /></a><br><sub>Nextcloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/felicloud"><img src="public/icons/providers/grid/felicloud.png" width="108" height="36" alt="Felicloud" /></a><br><sub>Felicloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/murena"><img src="public/icons/providers/grid/murena.png" width="108" height="36" alt="Murena" /></a><br><sub>Murena</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/tabdigital"><img src="public/icons/providers/grid/tabdigital.png" width="108" height="36" alt="TAB.DIGITAL" /></a><br><sub>TAB.DIGITAL</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/cloudme"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/cloudme.png"><img src="public/icons/providers/grid/cloudme-light.png" width="108" height="36" alt="CloudMe" /></picture></a><br><sub>CloudMe</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/puter"><img src="public/icons/providers/grid/puter.png" width="108" height="36" alt="Puter" /></a><br><sub>Puter</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/infinicloud"><img src="public/icons/providers/grid/infiniCloud.png" width="108" height="36" alt="InfiniCloud" /></a><br><sub>InfiniCloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/jianguoyun"><img src="public/icons/providers/grid/jianguoyun.png" width="108" height="36" alt="Jianguoyun" /></a><br><sub>Jianguoyun</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/seafile"><img src="public/icons/providers/grid/seafile.png" width="108" height="36" alt="Seafile" /></a><br><sub>Seafile</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/drivehq"><img src="public/icons/providers/grid/drivehq.png" width="108" height="36" alt="DriveHQ" /></a><br><sub>DriveHQ</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/mailru-cloud"><img src="public/icons/providers/grid/mailru-cloud.png" width="108" height="36" alt="Mail.ru Cloud" /></a><br><sub>Mail.ru Cloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/gmx"><img src="public/icons/providers/grid/gmx.png" width="108" height="36" alt="GMX" /></a><br><sub>GMX</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/mailcom"><img src="public/icons/providers/grid/mailcom.png" width="108" height="36" alt="mail.com" /></a><br><sub>mail.com</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/lifetimecloud"><img src="public/icons/providers/grid/lifetimecloud.png" width="108" height="36" alt="LifetimeCloud" /></a><br><sub>LifetimeCloud</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/hetzner-storage-box"><img src="public/icons/providers/grid/hetzner.png" width="108" height="36" alt="Hetzner Storage Box" /></a><br><sub>Hetzner Storage Box</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/github"><picture><source media="(prefers-color-scheme: dark)" srcset="public/icons/providers/grid/github.png"><img src="public/icons/providers/grid/github-light.png" width="108" height="36" alt="GitHub" /></picture></a><br><sub>GitHub</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/gitlab"><img src="public/icons/providers/grid/gitlab.png" width="108" height="36" alt="GitLab" /></a><br><sub>GitLab</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/sourceforge"><img src="public/icons/providers/grid/sourceforge.png" width="108" height="36" alt="SourceForge" /></a><br><sub>SourceForge</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/immich"><img src="public/icons/providers/grid/immich.png" width="108" height="36" alt="Immich" /></a><br><sub>Immich</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/pixelunion"><img src="public/icons/providers/grid/pixelunion.png" width="108" height="36" alt="PixelUnion" /></a><br><sub>PixelUnion</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/imagekit"><img src="public/icons/providers/grid/imagekit.png" width="108" height="36" alt="ImageKit" /></a><br><sub>ImageKit</sub></td>
    <td align="center"><a href="https://docs.aeroftp.app/providers/uploadcare"><img src="public/icons/providers/grid/uploadcare.png" width="108" height="36" alt="Uploadcare" /></a><br><sub>Uploadcare</sub></td>
  </tr>
  <tr>
    <td align="center"><a href="https://docs.aeroftp.app/providers/cloudinary"><img src="public/icons/providers/grid/cloudinary.png" width="108" height="36" alt="Cloudinary" /></a><br><sub>Cloudinary</sub></td>
  </tr>
</table>

<!-- END PROVIDERS-GRID -->

<p align="center">
  <sub>+ FTP, FTPS, SFTP, SCP, WebDAV, Swift protocols</sub><br>
  <sub>We reached out directly to providers to ensure quality integration.</sub><br>
  <sub>Special thanks to MEGA, Koofr, FileLu, Felicloud, Storj, pCloud, IDrive, Jottacloud, InfiniCLOUD, Blomp, and SourceForge for their responsive technical support.</sub><br>
  <sub>AeroFTP is listed among the <a href="https://www.blomp.com/apps/aeroftp/">apps that work with Blomp</a> and in the <a href="https://storj.dev/dcs/third-party-tools/aeroftp">third-party tools documented by Storj</a>.</sub>
</p>

<!-- The grid above is curated for layout; the table below is generated from
     src/components/providerCatalog.ts (the single source of truth) and kept in
     sync by a drift-guard test, so this README, aeroftp.app and docs.aeroftp.app
     no longer drift. Regenerate with `npm run gen:providers-table`. See docs/PROVIDERS.md. -->

<details>
<summary><b>Full provider matrix</b> (generated from the catalog, always in sync)</summary>

<!-- BEGIN PROVIDERS-TABLE -->

<!-- Generated from src/components/providerCatalog.ts by `npm run gen:providers-table`. Do not edit by hand. -->

| Provider | HQ | Free tier | Connection methods |
| --- | --- | --- | --- |
| 4shared | VG | 15 GB | OAuth, WebDAV |
| Akamai Cloud | US | paid plan | S3* |
| Alibaba OSS | CN | new-user trial, overseas | S3* |
| Altare | US | 10 GB (5 buckets) | S3 |
| Amazon Web Services (AWS) | US | 12-month trial | S3* |
| Backblaze B2 | US | 10 GB | API, S3 |
| Blomp | US | 40 GB (+40 GB per referral) | Swift |
| Box | US | 10 GB | OAuth |
| Cloudflare R2 | US | 10 GB (egress-free, card req.) | S3* |
| Cloudinary | US | credit-based | API |
| CloudMe | SE | 3 GB | WebDAV |
| Coritan | US | 10 GB | S3 |
| DigitalOcean Spaces | US | paid plan | S3* |
| Dosya | AU | 5 GB | API, S3, WebDAV, SFTP |
| Drime | FR | 20 GB | API |
| DriveHQ | US | 5 GB | WebDAV |
| Dropbox | US | 2 GB | OAuth |
| Edge Storage | GB | 5 GB | S3* |
| Fastly | US | 5 GB (card req.) | S3* |
| Felicloud | EU | 10 GB (Nextcloud host) | WebDAV |
| Filebase | US | 5 GB | S3 |
| FileLu | US | 1 GB | API, FTP, WebDAV, S5 (S3) |
| Filen | DE | 10 GB (E2E) | API, S3, WebDAV |
| GitHub | US | repo storage | API |
| GitLab | US | repo storage | API |
| GMX | DE | 2 GB (app password required) | WebDAV |
| Google Cloud Storage | US | 5 GB (always-free, card req.) | S3* |
| Google Drive | US | 15 GB | OAuth |
| Hetzner Storage Box | DE | paid plan | SFTP* |
| IBM Cloud Object Storage | US | 12-month trial | S3* |
| IDrive e2 | US | 7-day trial | S3* |
| ImageKit | IN | 20 GB (media CDN) | API |
| Immich | - | self-hosted | API |
| InfiniCloud | JP | 25 GB | WebDAV |
| Internxt | ES | 1 GB (E2E) | API |
| Jianguoyun | CN | 3 GB (monthly traffic cap) | WebDAV |
| Jottacloud | NO | 5 GB | API |
| kDrive | CH | 15 GB | API |
| Koofr | SI | 10 GB | API, WebDAV |
| LifetimeCloud | IT | 1 GB (limited: 50 files, 50 MB per file) | WebDAV |
| mail.com | US | 2 GB (app password required) | WebDAV |
| Mail.ru Cloud | RU | 8 GB (app password required) | WebDAV |
| MEGA | NZ | 20 GB (E2E) | API, MEGAcmd, S4 (S3)* |
| Microsoft Azure Blob | US | 12-month trial | Blob* |
| Microsoft OneDrive | US | 5 GB | OAuth |
| MinIO | - | self-hosted | S3 |
| Murena | EU | 1 GB (Nextcloud host) | WebDAV |
| Neon Object Storage | US | 5 GB (per project) | S3 |
| Nextcloud | - | self-hosted | WebDAV |
| OpenDrive | US | 5 GB | API, WebDAV |
| OpenStack Swift | - | self-hosted, Keystone v2/TempAuth | Swift |
| Oracle Cloud | US | 20 GB (always-free, card req.) | S3* |
| pCloud Drive | CH | 10 GB | OAuth, WebDAV* |
| PixelUnion | EU | 16 GB (managed Immich) | API |
| Proton Drive | CH | 5 GB (E2E) | API / CLI |
| Puter | US | 200 MB (limited: 200 MB in total) | WebDAV |
| Quotaless | - | trial / invite | S3*, WebDAV* |
| S3Drive | - | 12 GB (via Storj) | S3 |
| Scaleway | FR | 90-day trial, 750 GB | S3* |
| Seafile | - | self-hosted | WebDAV |
| SourceForge | US | OSS hosting | SFTP |
| Storj | US | 30-day trial | S3* |
| STRG | AT | 10 GB | S3* |
| TAB.DIGITAL | EU | 8 GB (managed Nextcloud) | WebDAV |
| Telnyx | US | 10 GB (US regions only) | S3 |
| Tencent COS | CN | 6-month trial | S3* |
| Tigris Data | US | 5 GB | S3 |
| Twake Drive | FR | 5 GB | OAuth |
| Uploadcare | US | 1 GB (media CDN) | API |
| Wasabi | US | 30-day trial | S3* |
| Yandex Disk | RU | 5 GB | OAuth, WebDAV* |
| Yandex Object Storage | RU | 1 GB (always-free, card req.) | S3* |
| Zoho WorkDrive | IN | 5 GB | OAuth |

<sub>73 providers, 90 connection methods. `*` marks a paid / credit-card-gated plan. HQ is the ISO 3166-1 alpha-2 of the company HQ (EU = pan-European). Free-tier sizes are approximate: verify with the provider.</sub>

<!-- END PROVIDERS-TABLE -->

</details>

> [!TIP]
> See the [protocol features matrix](docs/PROTOCOL-FEATURES.md) for full per-provider capabilities.

### Profile Bridge

AeroFTP bridges server profiles with **15 third-party tools**, bidirectionally (import and export), from a unified interface in the GUI (Settings > Export/Import > Bridge) and the CLI (`aeroftp import <tool>` / `aeroftp export <tool>`). Recovered credentials are upgraded into the AES-256-GCM encrypted vault on import and re-encoded into each tool's native format on export. Duplicate detection shows which servers already exist, with the option to update credentials on re-import.

**File-transfer & SSH clients**

| Tool | Config / file | Protocols | Credentials |
|---|---|---|---|
| **rclone** | `rclone.conf` (INI) | 26 backend types, plus `crypt` and `alias` remotes | Full (AES-256-CTR, published key) |
| **WinSCP** | `WinSCP.ini` (INI) | SFTP, FTP, FTPS, S3 (WebDAV export in GUI bridge only; SCP on import only) | Full (XOR obfuscation) |
| **FileZilla** | `sitemanager.xml` (XML) | FTP, FTPS, SFTP, S3 | Full (Base64) |
| **lftp** | `rc` / bookmarks | FTP, FTPS, SFTP, WebDAV | Limited |
| **Cyberduck** | `.duck` bookmark (plist/XML) | FTP, FTPS, SFTP, WebDAV, S3 | Metadata only (keychain) |
| **MobaXterm** | `MobaXterm.ini` | FTP, FTPS, SFTP | Limited (host-bound) |
| **PuTTY** | registry `.reg` export | SFTP | Metadata only |
| **OpenSSH** | `ssh config` | SFTP | Metadata only (key / agent) |
| **Dreamweaver** | `.ste` site export (XML) | FTP, FTPS, SFTP, WebDAV | Full |

**S3 / object-storage tools**

| Tool | Config / file | Protocols | Credentials |
|---|---|---|---|
| **AWS CLI** | `credentials` / `config` (INI) | S3 | Full |
| **MinIO Client (mc)** | `config.json` (JSON) | S3 | Full |
| **s3cmd** | `.s3cfg` (INI) | S3, SFTP, WebDAV | Full |

**Backup tools**

| Tool | Config / file | Protocols | Credentials |
|---|---|---|---|
| **Kopia** | `repository.config` (JSON) | S3, SFTP, WebDAV | Full |
| **restic** | env script (`RESTIC_REPOSITORY` + AWS env) | S3, SFTP, WebDAV | Full |
| **Duplicacy** | `preferences` (JSON) | S3, SFTP, WebDAV | Limited |

> [!NOTE]
> **Credentials:** *Full* = the secret is recovered and upgraded into the vault; *Limited* = only part of the secret material (host-bound or optional); *Metadata only* = connection metadata is imported but the secret stays in the OS keychain / SSH agent / an interactive prompt. The three original tools keep dedicated bridge pages: **[rclone](https://docs.aeroftp.app/features/rclone)**, **[WinSCP](https://docs.aeroftp.app/features/winscp)**, **[FileZilla](https://docs.aeroftp.app/features/filezilla)**.

> [!TIP]
> **Full compatibility matrix:** for the per-protocol and per-provider breakdown of every bridge (including which native cloud providers travel only through rclone), see the [Bridge compatibility matrix](docs/BRIDGE-COMPATIBILITY.md).

> [!NOTE]
> **rclone crypt interop (full read/write):** in addition to profile import/export, AeroFTP can browse, decrypt **and re-encrypt** existing `rclone crypt` remotes natively. Upload, download, rename, and delete all stream through a transparent crypto overlay session: the underlying provider sees only encrypted blobs and obfuscated filenames, while the UI shows plaintext paths. See the **[rclone crypt page](https://docs.aeroftp.app/features/rclone-crypt)**.

> [!TIP]
> **rclone filter conversion:** `aeroftp-cli import rclone-filter <path>` converts an rclone `--filter-from` file (with `+`/`-` rules and `#` comments) into an `.aeroignore` file. Rule order is reversed automatically to preserve rclone's first-match-wins semantics under gitignore last-match-wins. Brace alternation `{a,b}` and `!` reset directives are reported as warnings since they have no direct gitignore equivalent.

### Hosting Provider Integration

Web hosting providers can generate encrypted `.aeroftp` connection profiles from their control panels, so customers can import pre-configured FTP/SFTP connections with a single click - no manual setup, no credentials in plaintext emails.

> [!TIP]
> See the [Hosting Integration Guide](docs/HOSTING-INTEGRATION.md) for the file format specification, encryption details, and ready-to-use code examples in Python and Node.js.

---

## File Formats

AeroFTP defines eight user-facing file formats. Each has a single purpose and a distinct extension; desktop file associations for `.aerozip`, `.aerovault`, `.aeroftp-script`, `.aeroftp` and `.aeroftp-keystore` are registered on Windows, macOS, and Linux, with `.aerozip` shipping CLI create/list/extract first. They are ordered from simplest to most advanced: compression, then encryption, then error correction, then the profile / script / keystore family.

| Extension | Purpose | Encryption | Carries |
|---|---|---|---|
| <img src="src-tauri/icons/mimetypes/application-x-aerozip-64.png" width="32" height="32" alt="" /><br>`.aerozip` | Plaintext recoverable archive (`aeroftp-cli archive create/list/extract`) | None - integrity + Reed-Solomon recovery, **not confidentiality** | Arbitrary files and folders inside a compressed, self-healing archive readable by anyone with the file |
| <img src="src-tauri/icons/mimetypes/application-x-aerovault-64.png" width="32" height="32" alt="" /><br>`.aerovault` | Encrypted container (alternative to Cryptomator / `.zip` / `.rar`) | AES-256-GCM-SIV + Argon2id | Arbitrary files and folders inside a single sealed archive |
| <img src="src-tauri/icons/mimetypes/application-x-aeroftp-script-64.png" width="32" height="32" alt="" /><br>`.aerocorrect` | Detached Reed-Solomon recovery sidecar (magic `AEROCORR`, format v2), par2-style; shared by AeroVault and AeroSync. The protected file stays byte-identical | None - integrity + recovery, **not confidentiality** | Content-SHA-bound reconstruction parity for a sibling file or vault; selectable overhead (~7% / ~15% / ~25% / ~30%) |
| <img src="src-tauri/icons/mimetypes/application-x-aeroftp-script-64.png" width="32" height="32" alt="" /><br>`.aeroignore` | Ignore-pattern file (gitignore-style, last-match-wins) for AeroSync and transfers; convert from rclone filters with `aeroftp-cli import rclone-filter` | None (no secrets) | Exclude / include glob rules; references no credentials |
| <img src="src-tauri/icons/mimetypes/application-x-aeroftp-script-64.png" width="32" height="32" alt="" /><br>`.aerosync` | Shareable AeroSync template: direction, mode, exclusions, verify policy and Plan settings, exported and imported from the AeroSync dialog | None (no secrets) | Sync settings only; paths and saved-profile names, never credentials |
| <img src="src-tauri/icons/mimetypes/application-x-aeroftp-script-64.png" width="32" height="32" alt="" /><br>`.aeroftp-script` | Portable batch script for `aeroftp-cli batch` (safer alternative to `.sh` / `.ps1`, runs on every OS where AeroFTP is supported) | None (no secrets) | AeroFTP CLI command lines; references saved profiles by name, never inline credentials |
| <img src="src-tauri/icons/mimetypes/application-x-aeroftp-64.png" width="32" height="32" alt="" /><br>`.aeroftp` | Server-profile export and cross-tool exchange format (bridge with rclone / WinSCP / FileZilla) | AES-256-GCM + Argon2id | Selected saved profiles (host, user, protocol, paths). With *include credentials* on, also per-profile passwords and per-profile OAuth / Jottacloud tokens |
| <img src="src-tauri/icons/mimetypes/application-x-aeroftp-keystore-64.png" width="32" height="32" alt="" /><br>`.aeroftp-keystore` | Full vault backup | AES-256-GCM + Argon2id | Everything in the vault: every profile, every credential, AI provider keys, app settings, theme and background preferences, AI chats |

`.aerovault`, `.aeroftp` and `.aeroftp-keystore` are encrypted with a user-chosen password at seal / export time. `.aerozip` is plaintext on purpose: it provides integrity and recovery (Reed-Solomon parity is on by default and opt-out, `--recovery-level 0` for a smaller parity-free archive), not secrecy, and `.aerocorrect` is the detached form of that same recovery parity, carrying no secrets. `.aeroignore`, `.aerosync` and `.aeroftp-script` are also plaintext on purpose: they never carry secrets, so they can be checked into a repository, scheduled by cron / Task Scheduler, or shared with a teammate without any vault round-trip.

---

## The Aero Family

```
AeroFTP
├── AeroCloud    - Personal cloud (supported server and cloud profiles, sync, share)
├── AeroFile     - Professional file manager (multi-file Properties, recursive search, default-app routing)
├── AeroShare    - Peer-to-peer user-to-user transfer (end-to-end encrypted, no server in the middle) [Beta]
├── AeroMount    - Persistent FUSE / WebDAV mounts with cross-platform autostart (the Mount Manager)
├── AeroSync     - Bidirectional sync engine
│   └── AeroRsync    - Native Rust delta sync (clean-room rsync protocol 31)
├── AeroVault    - Military-grade encryption
├── AeroTools    - Code editor + Terminal + AI chat
│   └── AeroAgent    - AI-powered assistant (86 built-in tools, 26 providers)
├── AeroFTP CLI  - Production command-line client (vault profiles, JSON output, batch scripting, daemon, FUSE mount, crypt, ncdu, agent discovery)
└── AeroPlayer   - Media player with visualizers
```

---

### AeroCloud - Your Personal Cloud

[Full documentation →](https://docs.aeroftp.app/features/aerocloud.html)

Turn a supported server or cloud account into a private personal cloud. Choose from the profiles offered in AeroCloud setup for bidirectional sync, selective sync, file versioning, .aeroignore, share links, and per-project folders. SCP connections are available in AeroFTP but are not yet offered by AeroCloud setup. Background tray sync includes native OS file manager badges (Nautilus, Nemo, Windows Explorer). See the [protocol features matrix](docs/PROTOCOL-FEATURES.md) for full per-provider capabilities.

---

### AeroFile - Professional File Manager

[Full documentation →](https://docs.aeroftp.app/features/aerofile.html)

A full-featured local file manager built into AeroFTP. Toggle between remote and local modes, or use both side-by-side. Three view modes (list, grid, large icons), Places sidebar with drives and network shares, Quick Look preview (Space), drag-and-drop transfers, batch rename, duplicate finder, disk usage treemap, trash browser, properties dialog with checksums, and 20+ keyboard shortcuts.

**v3.7.1 polish**: aggregate **multi-file Properties** dialog (Windows-style mixed-state indicators across the selection), **recursive `*` flatten search** that lists every descendant under the current directory in one shot, **smart "Open with default app"** routing in the right-click menu (vault containers open in AeroFTP, scripts drop into the AeroTools Terminal with the right shell prefix, anything else goes through the OS), and a **PathBar** with empty-area edit mode plus a trailing chevron dropdown over first-generation subdirectories.

**Dual panel (v3.7.9, Slice A)**: two local panels side by side in AeroFile mode, toggled via the Columns icon in the toolbar or `Ctrl+Shift+D`. Full keyboard parity on the second panel (F2 / Delete / Enter / Backspace / clipboard / Quick Look / properties / arrows / Shift+arrow / Home / End all route to the focused pane; Tab cycles between local and local2). Total-Commander shortcuts: **F5** copies the selection to the other panel, **F6** moves it, **F7** creates a folder in the focused panel. Drag-and-drop between the two panes uses the existing `rename_local_file` / `copy_local_file` backend; Ctrl+drag switches from move (default) to copy. The separator is resizable from mouse and from keyboard (Arrow Left/Right ±10%, Home/End to extremes, Enter/Space to reset to 50/50). Unified tab strip with L / R markers and per-panel persistence. Slice B (each pane configurable as a local path or as a saved remote profile) and Slice C (FreeFileSync-style compare / mirror / backup / bisync workflows on top) shipped in v3.8.0. Tracked in [issue #162](https://github.com/axpdev-lab/aeroftp/issues/162) section 2.

---

### AeroMount - the Mount Manager

[Full documentation →](https://docs.aeroftp.app/features/mount-manager.html)

**AeroMount** is the Mount Manager of AeroFTP, reachable from File > AeroMount, the My Servers toolbar, and the connected remote address bar. Save multiple FUSE / WebDAV mount configs (profile, remote path, mountpoint, read-only, cache TTL, allow-other, auto-start) in either a plaintext sidecar JSON (default, daemon-friendly) or in the encrypted vault, toggleable from the dialog header. Per-row Mount / Unmount / Open in file manager / Edit / Delete actions, with a "Pick free drive letter" helper on Windows.

- **Cross-platform autostart**: installs `~/.config/systemd/user/aeroftp-mount-<id>.service` units on Linux (Type=simple, Restart=on-failure) and Task Scheduler ONLOGON entries on Windows. Master-password vault mode blocks autostart with a clear UI explanation since the daemon cannot prompt for a password.
- **Open mount in file manager**: a one-click action on the My Servers context menu that auto-creates a sensible default mount for the selected profile when none exists yet, waits 800 ms for the FUSE / WebDAV layer to settle, then opens the OS file manager at the mountpoint.
- **No secrets in mount configs**: credentials are always resolved by the spawned `aeroftp-cli` through `--profile` against the same vault the GUI uses, mount configs only carry the profile id.
- **Read-only vault mount + Save-All (v4.0.9, Linux first)**: mount an *unlocked* Cryptomator vault, `.aerovault` or `.aerozip` as a read-only filesystem to browse its decrypted contents in your OS file manager, or run **Save-All** to export the whole decrypted tree in one shot to a folder, a `.zip` or a `.aerozip`. The password is passed to the mount process over stdin and never stored, and the mount auto-unmounts when you lock the vault or quit. macOS and Windows are a later step.

---

### AeroSync - Bidirectional Sync Engine

[Full documentation →](https://docs.aeroftp.app/features/aerosync.html)

Enterprise-grade file synchronization built for real-world reliability. Three sync profiles (Mirror, Two-way, Backup), conflict resolution center with per-file strategies, SHA-256 checksum verification, transfer journal with checkpoint/resume, configurable retry with exponential backoff, bandwidth control, post-transfer verification (4 policies), and structured error taxonomy with 11 kinds (10 specific kinds plus Unknown). Integrates with AeroCloud for background tray sync.

<p align="center">
  <img src="docs/images/aerosync-demo.webp" alt="AeroSync demo: comparing an FTP folder with a local folder, then uploading the four missing files" width="800">
</p>

---

### Cross-Profile Transfer

Copy files and whole folders from one saved profile to another, for example from an FTP server to S3 storage. Choose the source and the destination, preview the plan, then start the copy. Each file passes through a temporary file on your computer, which AeroFTP tries to remove when its copy ends, also after an error or a stop. If the removal fails, or if AeroFTP is killed during a copy, that file can stay in the system's temporary folder. The same copy is available in the CLI with `aeroftp-cli transfer`.

<p align="center">
  <img src="docs/images/cross-profile-demo.webp" alt="Cross-Profile Transfer demo: copying a website folder with 17 files from an FTP server to S3 storage" width="800">
</p>

---

### AeroShare - Peer-to-Peer Transfer (Beta)

[Full documentation →](docs/AEROSHARE-P2P.md)

Send a file or a folder straight to another person, end-to-end encrypted, with no server in the middle. AeroShare opens a direct peer-to-peer channel between the two devices (built on iroh 1.0 with Mainline-DHT discovery and federated relays as fallback), so the bytes never pass through a hosted account. Always-on at launch: a Discover tile with a 256-bit E2E badge, a **+friend** button in the titlebar, a draggable hub dialog and a status-bar receiver indicator. Add a friend or share a folder and the feature auto-activates; the standing receive loop is opt-in (a one-time prompt, changeable from Settings) so you decide when your device accepts incoming transfers. Each sender gets their own Inbox and an address book remembers the people you exchange with.

This is a **Beta preview** shipping in v4.1.0. The transport is hardened (iroh 1.0 cleared the prior dependency advisories) and decentralized by design, with more of the surface and notifications still being refined.

---

### AeroRsync - Native Rust Delta Sync

[Full documentation →](https://docs.aeroftp.app/features/aerorsync.html) · [Parity reference →](docs/PROTOCOL-RSYNC-COMPARE.md)

Independent clean-room Rust implementation of the rsync **wire protocol 31**. AeroRsync speaks bytes-on-wire to a standard remote `rsync --server`, so AeroFTP does byte-level delta sync **without an `rsync` binary on the client** - no `rsync.exe` bundle, no MSYS2, no WSL. That is the whole reason it exists: on Unix `rsync` is already everywhere, on Windows it is not, and bundling a GPL binary or demanding WSL would have split the product into a first-class Unix and a second-class Windows.

It does **not** replace rsync. It talks to it.

**Where it runs.** The Cargo feature `aerorsync` is compiled by default, and the runtime toggle (Settings → Advanced) has been ON by default in `Auto` mode since v3.8.0. On Unix `Auto` attempts the native engine first and keeps the classic `rsync` binary as a fallback; on Windows the native engine is the only delta path. Soft conditions (file below `min_file_size`, no key on disk, no remote `rsync`) route back to a plain upload; security failures (host-key mismatch, permission denied) are hard errors and never silently downgrade.

**Where it is wired.** AeroSync delta transfers, Cross-Profile SFTP-to-SFTP, and AeroTools Code Editor saves against a remote file - a one-line change to a 5 MB file ships only the differing blocks. `AerorsyncBatch` reuses one SSH session for N files in a sync batch, and `SyncReport` surfaces `delta_files` and `bytes_on_wire` so the UI shows which files took the optimized path and what it saved.

**Compression on the wire.** rsync negotiates which compressor carries the literal data, and the winner is the first name in **your own** advertised list that the peer also offers. That makes the list a promise, not a wish: AeroRsync advertises `zstd zlibx none` and drives all three, rather than mirroring stock rsync's `zstd lz4 zlibx zlib none` and hoping. Every rsync built before 3.2.0 has no zstd at all, which covers NAS firmware, embedded boxes and older LTS images, and those peers land on `zlibx`: raw deflate on one session-wide stream with a `Z_SYNC_FLUSH` boundary per record, pinned against a captured **rsync 3.1.3** wire oracle that runs in CI alongside the 3.2.7 lane. Plain `zlib` is declined on purpose and structurally: it also feeds matched-block data through the compressor history on both ends, so decoding it needs `inflateIncomp`, a function rsync patches into the zlib it bundles and which exists in neither the system zlib nor any Rust crate. That is precisely why upstream split `zlibx` out. Listing `none` last means the two lists always intersect, so a peer offering only codecs we decline still gets a working delta transfer, just an uncompressed one, instead of dropping off the native path entirely.

#### Measured against stock rsync

Same 50 MB files, same container, same SSH loopback, back-to-back on an idle 24-core machine. This historical run used `-logDtprcz`, producing the same server arguments as the AeroRsync capture profile at that time (`-logDtprcze.iLsfxCIvu`). The current product profile uses `-ltprcz` (plus `A`/`X` when enabled); these timings have not been remeasured with the current flags.

| Scenario | AeroRsync | stock rsync 3.2.7 |
|---|---|---|
| Cold upload, 50 MB incompressible | **1.07 s** | 1.37 s |
| Delta upload, 640 × 4 KiB changed | 2.00 s | **1.36 s** |
| Delta download, same change set | **1.31 s** | 1.34 s |
| Redundant upload (nothing to do) | **0.46 s** | 1.26 s |
| 20 × 256 KiB, one session per file | **4.98 s** | 25.25 s |
| 20 × 256 KiB, one recursive `rsync` call | *(no recursive scope)* | **1.31 s** |

Read honestly, that is three different results. AeroRsync wins where a process would have to be spawned - a cold upload, a no-op, and twenty small files one at a time, where `rsync` pays a fresh `ssh` plus `rsync` fork per file and AeroRsync opens an in-process session. It **loses the delta upload by ~30%** while putting the same work on the wire: 3,748,322 bytes against rsync's 3,743,589, a 0.13% difference, so the gap is CPU in the encode path and not the protocol. And rsync still does the whole 20-file tree in **one** invocation in 1.31 s, which is 3.8× better than AeroRsync's per-file path - that is the recursive-scope gap, and `AerorsyncBatch` is what closes it at the transport layer.

Repeated across three runs the timings move by a few percent and the byte counts do not move at all. Detailed methodology, dataset characterisation and the full parity matrix: [docs/PROTOCOL-RSYNC-COMPARE.md](docs/PROTOCOL-RSYNC-COMPARE.md).

#### What is verified

- **More than 950 unit tests** on the module, part of them pinned against frozen rsync 3.2.7 byte transcripts.
- **19 live tests in CI lane 3** against a real `rsync --server` in Docker: a byte-identical upload (sha256 match), streaming upload, a tree download whose local basis changes while its request is out (redone with full-length sums), symlinks both directions, `user.*` xattrs inline, out-of-band, binary-with-NUL and empty, the batch path over a single session, a symlink proving it does not inherit its target's attributes, POSIX access ACLs in both directions, and an unsupported compressor or checksum routing to the classic fallback.
- **8 live tests across the negotiated checksum matrix** - xxh128, xxh3, xxh64, md5, md4, sha1 - driving the production upload and download transports.

#### Known limits

Single file per invocation: AeroRsync is a delta accelerator, not a tree walker - enumeration, deletion and retention stay with AeroSync, which owns its own safety gates. Protocol 31 only, SSH remote-shell only: no `rsync://` daemon mode, and an endpoint negotiating protocol 27-30 falls back to a plain SFTP transfer without delta in Auto/Native mode. Unix users can explicitly choose Classic mode to use the installed stock rsync binary. Metadata preserved today is mtime, permissions, symlinks (Unix), `user.*` xattrs (Unix, `-X`) and POSIX.1e access ACLs (Linux only, opt-in, `-A`); **owner/group and device files are not implemented**, and hardlinks are structurally blocked until recursive scope exists, because detecting that two paths share an inode needs the whole file list.

One version note worth stating plainly: upstream rsync **dropped `sha1`** from the negotiated checksum list between 3.2.7 and 3.4.1. AeroRsync still implements it, and it works against peers that still offer it, but against a modern rsync it is simply not negotiable.

---

### Shaped Graph Transfer (DAG)

[Full documentation →](docs/DAG-TRANSFER-ENGINE.md)

Since **v4.0.0**, AeroFTP has a shared, provider-agnostic DAG core and production runners for selected transfer paths. The graph is not a promise that every surface uses every shape: the active call path, the provider binding, and the wire-level behavior are separate facts.

- **Single-file get/put** normally use the shaped-file runner; plain WebDAV and Nextcloud downloads take the provider-direct path, and `--transfer-engine dag|legacy` (or `AEROFTP_TRANSFER_ENGINE`) forces one engine for plain single-file transfers (completed SFTP delta transfers, resumed downloads and the desktop app's segmented downloads take their own paths). Multipart `UploadPart` nodes and the begin/part/complete/abort lifecycle are real; independent wire-level fan-out is currently available only where the provider supplies an independent transfer worker (S3, Backblaze B2, Azure Blob, Nextcloud chunked v2, kDrive chunked uploads above 64 MiB, Dropbox, Box, Filen, Drime and Uploadcare). Other providers may build multipart nodes but serialize provider calls through their shared session.
- **Batch and non-dry-run sync** stream their file list through a bounded frontier of per-file subgraphs instead of one static graph. Providers with a clone or session pool (S3, Backblaze B2, Azure Blob, WebDAV, SFTP, FTP, Dropbox, Box, Filen, Drime, Uploadcare, kDrive, Dosya native, Twake Drive, native Proton Drive and SCP on servers that support range reads) run files in parallel up to their live session ceiling; single-session providers, a failed clone probe and every delta request stay serial.
- **Server-side copy** is a production `shaped_copy` graph: the GUI copy, CLI `cp` and the CLI WebDAV `COPY` handler build one `ServerSideCopy` node, or an observable download then upload when the provider rejects the native copy with a recoverable error. A native copy moves no payload through the client, and no DAG `UploadPartCopy` claim is made.
- **Segmented downloads** run on the `shaped_ranges` graph, the only production range scheduler. Files at or above the 250 MiB cutoff use several range streams by default: 4 in the CLI (`--multi-thread-streams`), and in the desktop app 8 on SFTP, WebDAV, FTP and FTPS and 4 on S3. Smaller files, and providers whose range support is not proven or not yet measured, use one stream.

The GUI, CLI, and MCP adapters therefore share engine primitives where their call paths reach them, but wire behavior is provider- and operation-dependent: cross-profile copy still runs through its own temp-file bridge rather than one shared graph, and capabilities and runtime knobs are meaningful only on the command path that consumes them.

---

### AeroVault - Military-Grade Encryption

[Full documentation →](https://docs.aeroftp.app/features/aerovault.html)

![AES-256 encryption](https://img.shields.io/badge/encryption-AES--256-purple?logo=letsencrypt&logoColor=white)
[![Crates.io](https://img.shields.io/crates/v/aerovault)](https://crates.io/crates/aerovault)
[![docs.rs](https://docs.rs/aerovault/badge.svg)](https://docs.rs/aerovault)

Create, manage, and browse encrypted containers that protect your files with a security stack that exceeds industry standards. The encryption engine is published as the standalone [`aerovault`](https://github.com/axpdev-lab/aerovault) crate ([crates.io](https://crates.io/crates/aerovault) · [docs.rs](https://docs.rs/aerovault)) for use in any Rust project.

**AeroVault v2 (.aerovault containers)**

| Component | Algorithm | Details |
| --------- | --------- | ------- |
| **Content encryption** | AES-256-GCM-SIV (RFC 8452) | Nonce misuse-resistant - even nonce reuse doesn't compromise security |
| **Key wrapping** | AES-256-KW (RFC 3394) | Built-in integrity check on unwrap |
| **Filename encryption** | AES-256-SIV | Deterministic - file names are hidden, not just content |
| **Key derivation** | Argon2id | 128 MiB memory / 4 iterations / 4 parallelism (exceeds OWASP 2024) |
| **Header integrity** | HMAC-SHA512 | 512-bit MAC, quantum-resistance margin |
| **Cascade mode** | ChaCha20-Poly1305 | Optional double encryption layer for defense-in-depth |
| **Chunk size** | 64 KB | Per-chunk random nonce + authentication tag |

> [!NOTE]
> **Open format**: The `.aerovault` binary format is fully documented in the [AeroVault v2 Specification](docs/AEROVAULT-V2-SPEC.md) with implementation guides for Rust, Java, Python, Go, C, and JavaScript.

**AeroVault v3 (content-addressed, Archive tier)**

A content-addressed, deduplicating container that ships alongside v2 and is selectable as the **Archive** security level in the create dialog. v2 remains the default in the GUI and there is no automatic v2 → v3 migration; the full lifecycle is scriptable from the CLI for every format (`aeroftp-cli vault create/add/info/extract`, `--vault-version v1|v2|v3` with header auto-detect, `--cascade` for the v2 paranoid mode, `--receipt` for the technical telemetry). The reader/writer is shared with the standalone [`aerovault` crate](https://github.com/axpdev-lab/aerovault) ([crates.io](https://crates.io/crates/aerovault)).

| Component | Algorithm | Details |
| --------- | --------- | ------- |
| **Chunking** | Gear-CDC (content-defined) | Variable-size boundaries; same plaintext bytes always produce the same chunk so dedup is stable across edits |
| **Compression** | zstd, per chunk | Three profiles: fast (`-3`), balanced (`-9`), archive (`-19`) |
| **Content encryption** | AES-256-GCM-SIV (RFC 8452) | 96-bit random nonce per chunk + per-chunk AAD bound to block index and chunk id |
| **Chunk addressing** | BLAKE3 keyed, 128-bit | Content-addressed chunk id, also the dedup key |
| **Cipher integrity** | BLAKE3-256 | Pre-decryption check on cipher blocks; load-bearing for the v4 Error Correction layer |
| **Key derivation** | Argon2id | 128 MiB / t=4 / p=4, identical to v2; derives two independent KEKs via HKDF (encryption + MAC) |
| **Key wrapping** | AES-256-KW (RFC 3394) | Two independent random 256-bit working keys, one per KEK |
| **Header integrity** | HMAC-SHA512 | 1024-byte header, MAC verified before any key unwrap |
| **Extension area** | Reserved | Extension directory + payload region used by the v4 Error Correction layer; v3 readers skip non-critical unknown entries, reject critical unknown entries |

The wire layout, the wrapper IDs, and the forward-compat contract (`v3 + Error Correction = v4`, the v3 vault is byte-equivalent to "v4 with Error Correction turned off") are pinned in the [AeroVault v3 Specification](docs/AEROVAULT-V3-SPEC.md). Tracked in [issue #162](https://github.com/axpdev-lab/aeroftp/issues/162) section 4 / T-AEROVAULT-ECC.

**AeroVault v4 (v3 + Error Correction)**

v4 is not a new container format, it is v3 plus a Reed-Solomon Error Correction layer, so a v3 reader still opens a v4 vault (it ignores the parity). Recovery data can be **embedded** in the container, kept in a **detached** sibling sidecar that leaves the encrypted container byte-identical, or **both**.

| Component | Algorithm | Details |
| --------- | --------- | ------- |
| **Recovery codec** | Reed-Solomon (fixed grid) | Per-shard 16-byte truncated BLAKE3 localizes rot so only damaged shards are erased and rebuilt; a bad parity shard is detected and routed around |
| **Detached sidecar** | `.aerocorrect` (magic `AEROCORR`, format v2) | One unified, content-SHA-bound recovery format shared by the vault and AeroSync; protects any byte stream, par2-style |
| **Self-healing** | Triplicated locator + per-copy checksums | A lightly-corrupted sidecar still recovers; the bulk parity has no wholesale checksum because each shard self-checks |
| **Overhead levels** | Low ~7% / Medium ~15% / Quartile ~25% / High ~30% (or 5-50%) | Selectable target; the exact grid is stored in the payload so reconstruction is level-agnostic |
| **Repair contract** | Fail-closed, all-or-nothing | Rebuilt bytes are re-verified against the authenticated header MAC / manifest `cipher_hash` before the vault is persisted, so a foreign or corrupt sidecar can only make repair fail, never overwrite good data |

Exposed in the AeroVault GUI (create with Error Correction, scrub, repair) and the CLI (`vault create --error-correction`, `vault scrub`, `vault repair`, `export-parity`, `strip-parity`; the standalone `correct gen/verify/repair`; `sync --error-correction`). The `.aerocorrect` format is documented in [AeroVault v3 Specification section 11](docs/AEROVAULT-V3-SPEC.md#11-v4-evolution-note-t-aerovault-ecc-shipped) and is byte-identical with the standalone [`aerovault` crate](https://crates.io/crates/aerovault).

**Additional encryption features**:
- **Overlay session model (v3.7.0)**: open an `.aerovault` once, then route every list/upload/download/rename through the encrypted overlay transparently. The provider sees only opaque vault chunks; the UI shows plaintext entries and folders. A status badge in the header marks when the overlay is active.
- **Directory support**: Create nested folders inside vaults with encrypted directory entries, hierarchical navigation, and recursive delete
- **Cryptomator**: Create and browse Cryptomator format 8 vaults (scrypt + AES-SIV + AES-GCM) via context menu
- **Archive Browser**: Browse ZIP, 7z, TAR, RAR contents in-app without extracting. Selective single-file extraction
- **Archive Encryption**: ZIP and 7z with AES-256 password protection. Compression levels (Store/Fast/Normal/Maximum)

---

### AeroTools - Security Tools, Code Editor, Terminal & AI Chat

[Full documentation →](https://docs.aeroftp.app/features/aerotools.html)

Four independent launchers open **Security Tools** (Hash Forge, CryptoLab and Password Forge), **Monaco Editor** (VS Code engine, 50+ languages, remote file editing), **Terminal** (local PTY and SSH sessions, 13 themes, multiple tabs), and **AeroAgent AI Chat** with bidirectional editor sync.

#### AeroAgent - AI-Powered Assistant

<img src="https://img.shields.io/badge/AI%20providers-26-ff6600?logo=openai&logoColor=white" alt="26 AI providers" /> <img src="https://img.shields.io/badge/AI%20tools-86-ff6600" alt="86 AI tools" />

An AI assistant with **86 built-in tools** that work across local files and remote providers. Supports **26 AI providers** (OpenAI, Anthropic, Gemini, xAI, Ollama, DeepSeek, Mistral, Cerebras, SambaNova, Fireworks, Nvidia, and 15 more). Vision/multimodal, RAG indexing, plugin ecosystem, streaming responses, multi-step autonomous execution, native MCP server mode (78 MCP tool names), and Command Palette (Ctrl+Shift+P).

---

### Agent-Ready by Design

[Full documentation →](https://docs.aeroftp.app/features/agent-ready.html)

<img src="https://img.shields.io/badge/agent--ready-AI%20native-blueviolet" alt="Agent-ready, AI native" />

AeroFTP is built for both humans and AI agents. As agentic AI, computer use, and autonomous coding assistants become the standard way to interact with computers, AeroFTP provides native interfaces for both use cases.

**For AI Agents (CLI)**: Tools like Claude Code, Open Interpreter, Cline, Aider, Devin, Codex, Cursor Agent, Windsurf, and other agentic frameworks can call `aeroftp-cli` directly. Structured `--json` output, vault-based `--profile` credentials (agents never see passwords), semantic exit codes, and `.aeroftp-script` batch files make AeroFTP a first-class tool in any agent's toolkit. External agents can also invoke `aeroftp-cli agent` to orchestrate AeroAgent as a credential-isolating proxy for multi-server operations. See [Agent Orchestration](https://docs.aeroftp.app/features/agent-orchestration) for the full orchestration guide, CLI reference, and a verified field test report.

**For Humans (GUI + AeroAgent)**: The desktop app provides drag-and-drop file management with AeroAgent, the integrated AI assistant offering 86 built-in tools across local files and remote providers. AeroAgent supports multi-step autonomous execution, tool approval workflows with backend-enforced grants, and 26 AI providers.

---

### AeroFTP CLI - Command-Line Client

[Full documentation →](https://docs.aeroftp.app/cli/installation.html)

<img src="https://img.shields.io/badge/CLI-ready-blue?logo=gnubash&logoColor=white" alt="CLI ready" />

Production CLI sharing the same Rust backend as the GUI. 99 top-level commands (several grouping their own subcommands: `daemon`, `jobs`, `vault`, `archive`, `crypt`, `import`/`export`, `serve`, `users`, `groups`) across 8 transport protocols and 27 native provider integrations, encrypted vault profiles, JSON output, batch scripting, daemon mode with job queue, FUSE filesystem mounting, ncdu TUI explorer, zero-knowledge crypt overlay, single-file AeroVault containers (`vault`, all formats v1/v2/v3), plaintext `.aerozip` archives (`archive create/list/extract`), recursive used-storage scan (`df --scan`) with a manual total-cap override, and native MCP server mode for AI integration.

> [!TIP]
> **Short invocation**: every package ships a native dispatcher, so `aeroftp <subcommand>` and the built-in 4-character name `aftp` both route to the CLI; `aeroftp-cli` is kept for back-compat. An opt-in `aero` alias can be enabled with `aeroftp-cli alias-toggle aero` (idempotent, the same command turns it off). See the [Short Invocation](docs/CLI-GUIDE.md#short-invocation) section of the CLI Guide.

```bash
aeroftp-cli ls --profile "My Server" /var/www/ -l        # Vault profile (no credentials exposed)
aeroftp-cli get sftp://user@host "/data/*.csv"            # Glob download
aeroftp-cli check --profile "My Server" /local /remote  # Compare tree sizes; see CLI guide for checksum limits
aeroftp-cli archive create backup.aerozip ./docs       # Plaintext archive: recovery, not secrecy
aeroftp-cli sync --profile "My Server" /local /remote --watch      # Continuous bidirectional sync
aeroftp-cli serve http sftp://user@host /data             # Serve remote as local HTTP
aeroftp-cli serve webdav s3://key:secret@s3.aws.com       # Serve remote as local WebDAV
aeroftp-cli agent --mcp                                   # MCP server for Claude/Cursor/VS Code
aeroftp-cli mount /mnt/remote sftp://user@host             # FUSE filesystem
aeroftp-cli ncdu sftp://user@host /data                    # Interactive disk usage
aeroftp-cli daemon start                                   # Background job queue
```

**Key features**: `--profile` credential isolation for AI agents, `--json` structured output, semantic exit codes (0-11, 99 and 130), `.aeroftp-script` batch files, `archive create/list/extract` for plaintext `.aerozip` recovery archives, `check` / `cryptcheck` for local-vs-remote verification (size/checksum against cleartext or encrypted remotes), `dedupe` / `cleanup` for orphan management, `hashsum` for remote file hashing (sha256/md5/blake3), `link` for shareable URLs, `--bwlimit "08:00,512k 18:00,off"` time-based bandwidth schedule (local time), `serve http/webdav/ftp/sftp`, MCP server mode, `--immutable` append-only mode, `--files-from` selective transfers, `--fast-list` S3 optimization, bisync with `--conflict-mode rename`, `NO_COLOR` compliant. See the **[CLI Guide](https://docs.aeroftp.app/cli/installation.html)** and **[Credential Isolation](https://docs.aeroftp.app/credential-isolation)** docs.

**MCP server (78 tools)**: curated tools for agents covering safe / medium / destructive operation tiers: file ops (`aeroftp_list_files`, `aeroftp_read_file`, `aeroftp_upload_file`), batch (`aeroftp_delete_many`, `aeroftp_upload_many`), tree sync (`aeroftp_sync_tree` with per-file `delta_files[]` + `plan[]`), tree diff (`aeroftp_check_tree` with two-sided checksum + per-group caps + `omit_match`), preflight (`aeroftp_sync_doctor`, `aeroftp_reconcile`, `aeroftp_dedupe`), cross-profile copy (`aeroftp_transfer`, `aeroftp_transfer_tree` between two saved profiles in one batch), agent ergonomics (`aeroftp_agent_connect`, `aeroftp_speed`, `aeroftp_touch`, `aeroftp_cleanup`), profile authentication (`aeroftp_profile_auth` for headless OAuth and GitHub Device Flow or App credentials), and pool introspection (`aeroftp://connections` resource + `aeroftp_close_connection`). Real-time `notifications/progress` during uploads, downloads, and sync. The pool auto-recovers from transport-level failures (stale FTP data channels, broken pipes) without manual intervention. Pool reuse gives roughly **14x speedup** vs CLI cold-start on warm calls (measured 13-14 ms vs ~194 ms on Docker SFTP). Run `aeroftp-cli mcp` and plug it into Claude Desktop, Cursor, Windsurf, or VS Code via the [`axpdev-lab.aeroftp-mcp` extension](https://marketplace.visualstudio.com/items?itemName=axpdev-lab.aeroftp-mcp).

---

### AeroPlayer - Media Engine

[Full documentation →](https://docs.aeroftp.app/features/aeroplayer.html)

Built-in media player with 14 GPU-accelerated visualizer modes (Canvas 2D + WebGL 2 shaders), 10-band graphic EQ with presets, beat detection, and post-processing effects. Zero dependencies - native HTML5 Audio + Web Audio API.

---

## Privacy-Enhanced

AeroFTP incorporates privacy protections that go beyond what traditional file managers offer.

| Feature | Details |
| ------- | ------- |
| **Master Password** | Optional Argon2id vault encryption - all credentials locked behind a single password |
| **Multi-User Account Partition** | Optional per-user vault partitions (Argon2id-derived keys, AES partition encryption) with a boot-time Account Lock Screen, per-user profiles and AeroSync settings, an opt-in admin role with a last-admin guard, and a CLI `--user` flag. Single-user installs are unchanged; migration from an older keystore is automatic and idempotent. New in v4.0.0 |
| **Encrypted Vault** | Sensitive entries use AES-256-GCM; keyring/master-password modes and the permission-protected on-disk key fallback have distinct protection boundaries |
| **Zero Telemetry** | No product analytics or automatic crash reporting; enabled update checks, sync, health checks, AeroShare and MCP services can communicate in the background |
| **Memory Zeroization** | Secret buffers are zeroized on release; unlocked sessions retain the key material needed for their lifetime |
| **Clearable History** | Recent locations and other stored histories can be cleared through their respective controls |
| **Portable Deployment** | AppImage runs without installation; [privacy cleanup instructions](PRIVACY.md#data-stored-locally) cover data directories, logs and OS keyring entries |

See [SECURITY.md](SECURITY.md) for the security policy and architecture summary, and [docs.aeroftp.app/security](https://docs.aeroftp.app/security/overview) for the complete security documentation with encryption specs, AI security model, supply chain details, and audit history.

### Self-Hosted Continuous Audit

AeroFTP runs its own vulnerability audit pipeline that does not depend on any vendor SaaS. The pipeline aggregates three independent advisory databases (RustSec, npm registry, Google OSV) and cross-references findings against a documented suppression list with written rationales for every accepted advisory.

```bash
npm run security:report        # generate HTML + Markdown reports
npm run security:report -- --json    # machine-readable output
```

Output is published in [`docs/security/security-report-latest.md`](docs/security/security-report-latest.md) (rendered by GitHub; the HTML twin [`security-report-latest.html`](docs/security/security-report-latest.html) stays for local browser viewing). The script and suppression list ([`src-tauri/.cargo/audit.toml`](src-tauri/.cargo/audit.toml)) are in the repository. `npm run security:report` regenerates those reports on a developer machine. It is not a GitHub Actions step. The Checks workflow runs `cargo audit --deny warnings`. On a pull request that whole step is non-blocking. A push to `main` and the Monday run fail the job.

| Month | Version | Open | Suppressed (justified) | Notes |
|---|---|---|---|---|
| May 2026 | v3.7.5 | **0** | 25 | Closed CVE-2026-42184 (tauri origin confusion), GHSA-2p6r-x3vv-xqm2 (rpassword), 2x openssl GHSA |
| Jun 2026 | v4.0.5 | **0** | 23 | russh 0.61.2 cleared GHSA-wwx6-x28x-8259 (HIGH) + GHSA-hpv4-5h6f-wqr3 (MEDIUM) + SFTP parsing advisories; 2 suppressions removed |
| Jun 2026 | v4.0.7 | **0** | 28 | Full self-hosted run (`cargo audit` + `npm audit` + `osv-scanner` 2.4.0): 0 open, 28 advisories suppressed per `audit.toml`; dual blind AeroVault audit remediation shipped (grade A) |
| Nov 2026 | v4.2.6 (`main` at `9fe735ab8` plus this audit's changes) | **0** | 25 | Full self-hosted run (`cargo audit` 0.22.2 + `npm audit` + `osv-scanner` 2.4.0). The one open finding on `main` at `ccf3f4be9`, tokio RUSTSEC-2026-0386 in the test-only fake portal lockfile, was cleared by moving it to tokio 1.54.1; the scanned tree includes that change. 16 ignores that no longer matched any advisory were removed from `audit.toml`, which now lists 17 IDs. From this run a suppressed finding is one package version and one advisory, counted once across lockfiles; earlier rows counted one per lockfile record |
| Nov 2026 | v4.2.8+ (`main` at `5baea18e` plus the RUSTSEC-2026-0592 fix in peer-l0) | **0** | 35 | Full self-hosted run (`cargo-audit` 0.22.2 + `npm audit` 11.19.0 + `osv-scanner` 2.3.8): 0 open, 35 advisories suppressed per `audit.toml`. `url` 2.5.8 -> 2.5.9 in `src-tauri/peer-l0/Cargo.lock` cleared RUSTSEC-2026-0592; `cargo audit` is clean on all three lockfiles. The report is now also emitted as GitHub-rendered Markdown (`security-report-latest.md`) |
| Dec 2026 | v4.2.9 | **0** | 38 | Full self-hosted run (`cargo-audit` 0.22.2 + `npm audit` 11.21.3 + `osv-scanner` 2.4.0): 0 open, 38 advisories suppressed per `audit.toml` |
| Dec 2026 | v4.3.0 | **0** | 39 | Full self-hosted run (`cargo-audit` 0.22.2 + `npm audit` 11.21.3 + `osv-scanner` 2.3.8) on the release tree: 0 open, 39 advisories suppressed per `audit.toml`, among them `tao` RUSTSEC-2026-0717 and `zbus` RUSTSEC-2026-0724, accepted until Tauri moves to a fixed version. `field-offset`, withdrawn from the registry on 2026-12-27, moved to 0.3.8 |

The rows above are dated runs. Release preparation must use current audit results. Past Aikido Security reports remain linked in the Security Posture table below for archive.

### Security Posture

| Area | Details |
|---|---|
| **Self-Hosted Audit** | `cargo audit` + `npm audit` + `osv-scanner` aggregator with documented suppression list - dated results in the [checked-in report](docs/security/security-report-latest.md) ([HTML](docs/security/security-report-latest.html)); rerun for the release revision |
| **OpenSSF Best Practices** | [100% passing](https://www.bestpractices.dev/projects/11994) - all 67 criteria met |
| **Aikido Security** | Past audits archived - **Top 5% benchmark**, 0 open issues during trial period (Feb-May 2026) |
| **Socket.dev** | Supply chain SCA monitoring on every push - dependency risk scoring, typosquatting detection |
| **Snyk** | Pull-request checks and recurring tests on `main`: Snyk Open Source on the npm manifests, with automated fix PRs, and Snyk Code static analysis of the Rust, TypeScript, JavaScript and Python source. Snyk does not read Cargo manifests; `cargo audit` and `osv-scanner` cover the Rust dependencies. The first Snyk Code run (November 2026, `main` at `d508eb0fe`) reported 236 findings, each reviewed: none is exploitable in the shipped app. They are test fixtures, hashes a protocol requires (rsync, WebDAV Digest, OAuth 1.0a, Cryptomator, provider checksums) and development scripts |
| **CodeRabbit and Greptile** | Pull-request review. They are not a vulnerability scan and not a substitute for `cargo audit` |
| **Dependabot** | GitHub-native dependency alerts and auto-PRs cross-referenced against the self-hosted audit list |
| **Dependency Scanning** | npm/Cargo dependency graphs monitored through the configured CI and advisory workflows; counts depend on the locked revision |
| **SSH Key Exchange** | Post-quantum hybrids first: ML-KEM (`mlkem768x25519-sha256`, OpenSSH 9.9 and later) and sntrup761 (`sntrup761x25519-sha512`, OpenSSH 9.9 and later, and `sntrup761x25519-sha512@openssh.com`, the name earlier OpenSSH releases use), then Curve25519 and NIST ECDH; hybrid ML-DSA host keys accepted. This applies to SFTP, SCP and the russh delta login; a single delta transfer for a key-file profile uses libssh2's own key exchange list and classical host keys |
| **Supply Chain** | All GitHub Actions pinned to SHA hashes, Dependabot enabled, [Sigstore](https://sigstore.dev) signing with client-side verification |
| **Compliance** | Verified against OWASP Top 10, ISO 27001, CIS, NIS2, GDPR - 0 open issues ([March 2026 audit](docs/Security%20Audit%20Report%20axpdev-lab%20-%20March%202026.pdf)) |
| **Security Audits** | 300+ findings resolved across [9 independent audits](https://docs.aeroftp.app/security/audits) - grade A- |
| **Past Aikido Reports** | [March 2026](docs/Security%20Audit%20Report%20axpdev-lab%20-%20March%202026.pdf) - [February 2026](docs/Security%20Audit%20Report%20axpnet%20-%20February%202026.pdf) |

---

## Additional Features

### 8 Themes
Light, Dark, True Dark, Tokyo Night, Cyber, Green, Ice and Red Horse, plus Auto that follows the system - with themed icons, terminal colors, Monaco editor syntax, and CSS custom properties throughout.

### Security Toolkit (Cyber theme)
Hash Forge (MD5, SHA-1, SHA-256, SHA-512, BLAKE3), CryptoLab (AES-256-GCM, ChaCha20-Poly1305 encrypt/decrypt), Password Forge (CSPRNG + BIP39 passphrase generator with entropy display).

### 47 Languages at 100% Coverage

<img src="https://img.shields.io/badge/languages-47-orange" alt="47 languages" />

Quality-audited translations with native script integrity. Automatic browser language detection.

<table align="center">
  <tr>
    <td align="center">:gb: English</td>
    <td align="center">:it: Italian</td>
    <td align="center">:de: German</td>
    <td align="center">:es: Spanish</td>
    <td align="center">:fr: French</td>
  </tr>
  <tr>
    <td align="center">:portugal: Portuguese</td>
    <td align="center">:ru: Russian</td>
    <td align="center">:jp: Japanese</td>
    <td align="center">:kr: Korean</td>
    <td align="center">:cn: Chinese</td>
  </tr>
  <tr>
    <td align="center">:india: Hindi</td>
    <td align="center">:bangladesh: Bengali</td>
    <td align="center">:tr: Turkey</td>
    <td align="center">:poland: Polish</td>
    <td align="center">:netherlands: Dutch</td>
  </tr>
  <tr>
    <td align="center">:sweden: Swedish</td>
    <td align="center">:denmark: Danish</td>
    <td align="center">:norway: Norwegian</td>
    <td align="center">:finland: Finnish</td>
    <td align="center">:iceland: Icelandic</td>
  </tr>
  <tr>
    <td align="center">:czech_republic: Czech</td>
    <td align="center">:hungary: Hungarian</td>
    <td align="center">:romania: Romanian</td>
    <td align="center">:ukraine: Ukrainian</td>
    <td align="center">:greece: Greek</td>
  </tr>
  <tr>
    <td align="center">:thailand: Thai</td>
    <td align="center">:vietnam: Vietnamese</td>
    <td align="center">:indonesia: Indonesian</td>
    <td align="center">:malaysia: Malay</td>
    <td align="center">:philippines: Filipino</td>
  </tr>
  <tr>
    <td align="center">:cambodia: Khmer</td>
    <td align="center">:georgia: Georgian</td>
    <td align="center">:armenia: Armenian</td>
    <td align="center">:bulgaria: Bulgarian</td>
    <td align="center">:croatia: Croatian</td>
  </tr>
  <tr>
    <td align="center">:serbia: Serbian</td>
    <td align="center">:slovakia: Slovak</td>
    <td align="center">:slovenia: Slovenian</td>
    <td align="center">:macedonia: Macedonian</td>
    <td align="center">:estonia: Estonian</td>
  </tr>
  <tr>
    <td align="center">:lithuania: Lithuanian</td>
    <td align="center">:latvia: Latvian</td>
    <td align="center">:wales: Welsh</td>
    <td align="center">Catalan</td>
    <td align="center">Galician</td>
  </tr>
  <tr>
    <td align="center">Basque</td>
    <td align="center">:kenya: Swahili</td>
    <td align="center"></td>
    <td align="center"></td>
    <td align="center"></td>
  </tr>
</table>

### Auto-Updater
- In-app download with progress bar showing speed and ETA
- "Install & Restart" for .deb, .rpm, and AppImage - detached relaunch survives parent exit
- Non-intrusive update toast with auto-dismiss (StatusBar badge for persistent access)
- Periodic background check every 24 hours

---

## Installation

<p align="center">
  <a href="https://snapcraft.io/aeroftp"><img src="https://img.shields.io/badge/snap-aeroftp-blue?logo=snapcraft" alt="Snap Store" /></a>
  <a href="https://aur.archlinux.org/packages/aeroftp-bin"><img src="https://img.shields.io/badge/AUR-aeroftp--bin-1793D1?logo=archlinux&logoColor=white" alt="AUR" /></a>
  <a href="https://launchpad.net/aeroftp"><img src="https://img.shields.io/badge/Launchpad-aeroftp-F8C300?logo=launchpad&logoColor=black" alt="Launchpad" /></a>
  <a href="https://winstall.app/apps/axpnet.AeroFTP"><img src="https://img.shields.io/badge/winget-axpnet.AeroFTP-0078D4?logo=windows&logoColor=white" alt="Winget" /></a>
  <a href="https://sourceforge.net/projects/aeroftp/"><img src="https://img.shields.io/badge/SourceForge-AeroFTP-FF6600?logo=sourceforge&logoColor=white" alt="SourceForge" /></a>
</p>

### Linux

#### Snap Store
```bash
sudo snap install aeroftp
```

<p align="center">
  <a href="https://snapcraft.io/aeroftp">
    <img src="https://img.shields.io/badge/snap-aeroftp-blue?logo=snapcraft&logoColor=white&style=for-the-badge" alt="Get it from the Snap Store">
  </a>
</p>

> [!NOTE]
> Snap has limited filesystem access due to strict confinement. For full access, use .deb, .AppImage, or AUR.

#### AUR (Arch Linux)
```bash
yay -S aeroftp-bin
# or
paru -S aeroftp-bin
```

<p align="center">
  <a href="https://aur.archlinux.org/packages/aeroftp-bin">
    <img src="https://img.shields.io/badge/AUR-aeroftp--bin-1793D1?logo=archlinux&logoColor=white&style=for-the-badge" alt="Get it from AUR">
  </a>
</p>

> [!NOTE]
> Available on Arch Linux and derivatives (Manjaro, EndeavourOS, Garuda). Binary package - no compilation needed.

#### Flatpak (FlatPark)
```bash
flatpak remote-add --if-not-exists flatpark https://dl.flatpark.org/flatpark.flatpakrepo
flatpak install flatpark com.aeroftp.AeroFTP
```

> [!NOTE]
> Independent community repository, not run by the AeroFTP project; the package is marked developer-approved there and we contribute fixes to it. It installs the official `.deb` from our releases unmodified and follows every new release ([app page](https://flatpark.org/apps/com.aeroftp.AeroFTP)). The Flatpak ID stays `com.aeroftp.AeroFTP`. A Flatpak install keeps its own configuration, so on first run AeroFTP offers to import an existing native one (a copy, with the vault still locked behind its password).

#### Launchpad PPA (Ubuntu / Debian)

Visit [launchpad.net/aeroftp](https://launchpad.net/aeroftp) for PPA instructions and .deb packages.

#### AM / AppMan (AppImage package managers)

AeroFTP is available in [AM and AppMan](https://github.com/ivan-hc/AM), which install and update the AppImage for you:

```bash
am -i aeroftp        # system-wide (AM)
appman -i aeroftp    # per user, no root (AppMan)
```

#### Other Linux Formats
Download from [GitHub Releases](https://github.com/axpdev-lab/aeroftp/releases/latest):
- **.deb** - Ubuntu, Debian, Linux Mint, Pop!_OS
- **.rpm** - Fedora, openSUSE, RHEL
- **.AppImage** - Portable, runs on any distro ([AppImageHub](https://appimage.github.io/AeroFTP/))

The `.rpm` is signed with the project's OpenPGP key from v4.2.9 on (fingerprint `E6F7 42AC 0AD0 3434 DF72  FEAD 1D4F 4488 022D 7D42`). Import the key once before the first install: Fedora 45 and later refuse a package they cannot verify.
```bash
sudo rpm --import https://raw.githubusercontent.com/axpdev-lab/aeroftp/main/src-tauri/resources/RPM-GPG-KEY-aeroftp.asc
```
Updates installed from inside the app import the key shipped in the package on their own.

### Windows

#### Winget
```powershell
winget install axpnet.AeroFTP
```

> [!NOTE]
> Available on Windows 10 (1709+) and Windows 11. Requires [App Installer](https://apps.microsoft.com/detail/9NBLGGH4NNS1) from Microsoft Store.

#### Other Windows Formats
Download from [GitHub Releases](https://github.com/axpdev-lab/aeroftp/releases/latest):
- **.exe** - NSIS installer
- **.msi** - Windows Installer

> [!WARNING]
> Windows builds are not currently published on the Microsoft Store. The installer is not code-signed (no EV certificate), so Windows SmartScreen may show a warning on first run - this is safe to dismiss.

### macOS

Download from [GitHub Releases](https://github.com/axpdev-lab/aeroftp/releases/latest):
- **.dmg** - Apple Silicon (aarch64) and Intel (x64) disk images (separate per-architecture builds)

> [!WARNING]
> The macOS build is not notarized (no Apple Developer certificate), so macOS Gatekeeper blocks it on first launch. After you move AeroFTP to Applications, run this command once in Terminal, then open the app:
>
> ```bash
> sudo xattr -rd com.apple.quarantine /Applications/AeroFTP.app
> ```

### Verifying Release Integrity

All release artifacts are signed with [Sigstore](https://sigstore.dev) using keyless signing via GitHub OIDC. Each release includes `.sigstore.json` verification bundles.

Install [cosign](https://docs.sigstore.dev/cosign/system_config/installation/), then verify any downloaded artifact:

```bash
VERSION=X.Y.Z   # the release you downloaded
cosign verify-blob \
  --bundle "AeroFTP_${VERSION}_amd64.deb.sigstore.json" \
  --certificate-identity "https://github.com/axpdev-lab/aeroftp/.github/workflows/build.yml@refs/tags/v${VERSION}" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  "AeroFTP_${VERSION}_amd64.deb"
```

This proves the artifact was built by our CI pipeline from the tagged commit. Replace filenames and version with your download.

---

## Support the Project

AeroFTP is free and open source software. If you find it useful, please consider supporting its development:

<p align="center">
  <a href="https://github.com/sponsors/axpnet"><img src="https://img.shields.io/badge/sponsor-EA4AAA?logo=githubsponsors&logoColor=white" alt="GitHub Sponsors" /></a>
  <a href="https://buymeacoffee.com/axpnet"><img src="https://img.shields.io/badge/buy%20me%20a%20coffee-FFDD00?logo=buymeacoffee&logoColor=black" alt="Buy Me a Coffee" /></a>
  <a href="https://alternativeto.net/software/aeroftp/"><img src="https://img.shields.io/badge/AlternativeTo-AeroFTP-orange" alt="AlternativeTo" /></a>
</p>

### Sponsors

AeroFTP is sponsored by [Neon](https://neon.com) through the Neon Open Source Program.

<p align="center">
  <sub>Sponsored by</sub>
  <br><br>
  <a href="https://neon.com"><picture><source media="(prefers-color-scheme: dark)" srcset="icons/sponsors/neon-logo-dark-color.svg"><img src="icons/sponsors/neon-logo-light-color.svg" width="157" height="45" alt="Sponsored by Neon" /></picture></a>
</p>

### Donate

- **GitHub Sponsors**: [github.com/sponsors/axpnet](https://github.com/sponsors/axpnet)
- **Buy Me a Coffee**: [buymeacoffee.com/axpnet](https://buymeacoffee.com/axpnet)

### Cryptocurrency

- **Bitcoin (BTC)**: `bc1qdxur90s5j4s55rwe9rc9n95fau4rg3tfatfhkn`
- **Ethereum (ETH/EVM)**: `0x08F9D9C41E833539Fd733e19119A89f0664c3AeE`
- **Solana (SOL)**: `25A8sBNqzbR9rvrd3qyYwBkwirEh1pUiegUG6CrswHrd`
- **Litecoin (LTC)**: `LTk8iRvUqAtYyer8SPAkEAakpPXxfFY1D1`

### Contributing

Contributions are welcome. Report bugs in [Issues](https://github.com/axpdev-lab/aeroftp/issues), suggest features in [Discussions](https://github.com/axpdev-lab/aeroftp/discussions/categories/feature), and propose interface changes in [Design Threads](https://github.com/axpdev-lab/aeroftp/discussions/categories/design-threads). At this stage, maintainers handle UI implementation after the design is agreed; submit a UI pull request only when explicitly invited in the thread. See [CONTRIBUTING.md](CONTRIBUTING.md) for the full process, [GOVERNANCE.md](GOVERNANCE.md) for how the project is run, [SECURITY.md](SECURITY.md) for reporting vulnerabilities and [ACCESSIBILITY.md](ACCESSIBILITY.md) for accessibility support and reporting barriers.

---

## License

GPL-3.0-or-later - See [LICENSE](LICENSE) for details.

RAR extraction uses the UnRAR source code by Alexander Roshal (through the `unrar` crate, vendored `unrar_sys`), distributed under its own license, which allows it to be used and redistributed but forbids using it to re-create the RAR compression algorithm. AeroFTP only extracts RAR archives and never creates them. The UnRAR license is not a free-software license, and it is not GPL-compatible. For the full text of the UnRAR license, see [docs/UNRAR-LICENSE.md](docs/UNRAR-LICENSE.md); it is also reproduced in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md?raw=1), the notices the packages ship.

---

<p align="center">
  <a href="https://www.bestpractices.dev/projects/11994"><img src="https://www.bestpractices.dev/projects/11994/badge" alt="OpenSSF Best Practices" /></a>
</p>

<table align="center">
  <tr>
    <td align="center">
      <a href="https://openinventionnetwork.com/"><img src="icons/oin-2-0-stacked_80x80.png" alt="OIN 2.0 Community Member" width="170" height="80" /></a>
    </td>
    <td align="center">
      <a href="https://opensource.org"><img src="icons/Open_Source_Initiative_64x64.png" alt="Open Source Initiative Member" width="170" height="80" /></a>
    </td>
    <td align="center">
      <a href="https://sigstore.dev"><img src="icons/sigstore-signed.png" alt="Sigstore Signed" width="170" height="80" /></a>
    </td>
  </tr>
  <tr>
    <td align="center"><sub>OIN 2.0 Community Member</sub></td>
    <td align="center"><sub>OSI Individual Member</sub></td>
    <td align="center"><sub>Sigstore Signed Releases</sub></td>
  </tr>
</table>

<p align="center">
  <b>Code review and security tools</b>
</p>

<table align="center">
  <tr>
    <td align="center">
      <a href="https://www.coderabbit.ai"><img src="icons/coderabbit.png" alt="CodeRabbit" width="170" height="48" /></a>
    </td>
    <td align="center">
      <a href="https://www.greptile.com"><img src="icons/greptile.png" alt="Greptile" width="170" height="48" /></a>
    </td>
    <td align="center">
      <a href="https://aikido.dev"><img src="icons/aikido_security.png" alt="Aikido Security" width="170" height="48" /></a>
    </td>
  </tr>
  <tr>
    <td align="center"><sub>CodeRabbit</sub></td>
    <td align="center"><sub>Greptile</sub></td>
    <td align="center"><sub>Aikido Security</sub></td>
  </tr>
  <tr>
    <td align="center">
      <a href="https://socket.dev"><img src="icons/socket.png" alt="Socket.dev" width="170" height="48" /></a>
    </td>
    <td align="center">
      <a href="https://snyk.io"><img src="icons/snyk.png" alt="Snyk" width="170" height="48" /></a>
    </td>
    <td align="center">
      <a href="https://www.chainguard.dev"><img src="icons/chainguard.png" alt="Chainguard" width="170" height="48" /></a>
    </td>
  </tr>
  <tr>
    <td align="center"><sub>Socket.dev</sub></td>
    <td align="center"><sub>Snyk</sub></td>
    <td align="center"><sub>Chainguard</sub></td>
  </tr>
</table>

<p align="center">
  <a href="https://www.greptile.com/?utm_source=oss_badge&utm_medium=readme&utm_campaign=greptile_for_open_source"><img src="https://www.greptile.com/badge.svg" alt="Greptile: The War on Bugs" /></a>
</p>

<p align="center">
  <em>Built with</em><br>
  <img src="https://img.shields.io/badge/tauri-2-blue?logo=tauri&logoColor=white" alt="Tauri 2" />
  <img src="https://img.shields.io/badge/rust-backend-B7410E?logo=rust&logoColor=white" alt="Rust" />
  <img src="https://img.shields.io/badge/react-18-61DAFB?logo=react&logoColor=white" alt="React 18" />
  <img src="https://img.shields.io/badge/typescript-strict-3178C6?logo=typescript&logoColor=white" alt="TypeScript" />
</p>

---

<p align="center">
  <sub>
    Designed, architected and maintained by <a href="https://github.com/axpnet">axpnet</a>.<br>
    AI tools were used extensively for translations, code review,<br>
    implementation and documentation, always under strict human-defined specifications and patterns.<br>
    Every feature, design decision and architectural choice is human-driven.<br>
    AI accelerated development; it did not direct it.<br>
    <a href="AI-TRANSPARENCY.md">Full AI Transparency Statement</a>
  </sub>
</p>
