//! The FTP listing parser, shared by both FTP implementations.
//!
//! Two of them exist: `providers::ftp::FtpProvider` and the legacy
//! `crate::ftp::FtpManager`, which the AI agent fallback, `gui_tools`,
//! `cloud_service`, the transfer-queue scan and the no-protocol branch of the
//! file panel all still reach. Each carried its own copy of this parser and the
//! copies had drifted apart, so a defect fixed in one stayed open in the other.
//!
//! Parsing rows is independent of the connection. Listing::entries_for
//! applies the caller's completeness requirement and reports warnings.
//!
//! The three formats are one question with three grammars, so they live
//! together: `LIST` in its Unix and DOS dialects, and RFC 3659 `MLSD`.

use super::types::RemoteEntry;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};

/// Byte offset where whitespace-separated field `n` (0-based) begins.
///
/// The name has to be sliced out of the original line, not rebuilt from tokens.
/// Rebuilding joins with a single space, so a name containing two spaces comes
/// back with one, and every later operation addressed by that name (stat,
/// download, delete, rename) targets a path that does not exist. The bytes were
/// on the wire; only the reassembly was losing them.
fn field_start(line: &str, n: usize) -> Option<usize> {
    let mut seen = 0usize;
    let mut in_field = false;
    for (offset, ch) in line.char_indices() {
        if ch.is_whitespace() {
            in_field = false;
        } else if !in_field {
            if seen == n {
                return Some(offset);
            }
            in_field = true;
            seen += 1;
        }
    }
    None
}

/// The tail of the line from field `n` onward, verbatim.
///
/// Only a trailing CR or LF is trimmed. A trailing space is a legal, if
/// hostile, filename, and trimming it would reintroduce the same class of
/// defect from the other end.
fn field_tail(line: &str, n: usize) -> Option<&str> {
    let start = field_start(line, n)?;
    Some(line[start..].trim_end_matches(['\r', '\n']))
}

pub(crate) fn parse_listing(line: &str, base_path: &str) -> Option<RemoteEntry> {
    parse_listing_at(line, base_path, chrono::Utc::now().naive_utc())
}

/// [`parse_listing`] with the present given, which decides the year of a Unix
/// date that omits it.
pub(crate) fn parse_listing_at(
    line: &str,
    base_path: &str,
    now: NaiveDateTime,
) -> Option<RemoteEntry> {
    // Dispatch on the shape of the first token, and try ONE parser.
    //
    // Trying Unix and falling back to DOS made the FAILURE of the first parser
    // the criterion for choosing the second, and a DOS row whose name has
    // enough words to reach nine whitespace tokens satisfies the Unix parser:
    // the date lands in the permissions field, the size in the owner field, and
    // the caller receives a confident entry describing a file that does not
    // exist, while the real one is nowhere in the listing. A wrong entry is
    // worse than a dropped one, because an operation acts on it.
    //
    // `is_dos_date` already existed for this and could only ever guard the
    // inside of the DOS parser, where it arrived too late to decide anything.
    // A Unix permissions field cannot satisfy it, so no Unix row changes route.
    let first = line.split_whitespace().next()?;
    if is_dos_date(first) {
        parse_dos_listing(line, base_path)
    } else {
        parse_unix_listing(line, base_path, now)
    }
}

/// Read a size field, saying whether it was readable.
///
/// Three parsers answered this question three ways: two produced `0` without
/// saying so, and the DOS one rejected the whole row. `0` is not neutral, it
/// drives skip and overwrite decisions and cannot be told from an empty file;
/// and a rejected row is worse still in the context that matters, because a
/// file that vanishes from a SOURCE listing makes its counterpart on the
/// destination an orphan, and orphans get deleted.
///
/// So the entry is kept with `0` and the fact is reported, and all three agree.
/// `RemoteEntry.size` is a `u64` and still cannot say "unknown"; closing that
/// is a change to the shared type and is queued separately.
fn read_size(token: &str) -> (u64, bool) {
    match token.parse() {
        Ok(value) => (value, true),
        Err(_) => (0, false),
    }
}

/// Marker put on an entry whose size could not be read.
///
/// It travels with the entry rather than through a channel beside it, so a
/// consumer that cares can see it and the listing can count it without parsing
/// anything twice. `RemoteEntry.size` is a `u64` and cannot hold "unknown"
/// itself; until it can, this is where the fact lives instead of nowhere.
pub(crate) const SIZE_UNREADABLE: &str = "ftp.size_unreadable";

/// Marker put on an entry whose row does not confirm a regular file, a
/// directory or a symlink: a FIFO, socket or device row of `ls -l`, or an MLSx
/// row without a recognised `type` fact. `is_dir` and `is_symlink` are both
/// false for such a row, which is not the same as "this is a file".
pub(crate) const TYPE_UNCONFIRMED: &str = "ftp.type_unconfirmed";

/// The same verdict from any provider: the entry's metadata does not confirm
/// a regular file, a directory or a symlink (an SFTP entry with no file-type
/// bits, or a FIFO, socket or device). A receipt or any other check that needs
/// a regular file must read [`type_is_unconfirmed`], which sees both keys.
pub(crate) const ENTRY_TYPE_UNCONFIRMED: &str = "entry.type_unconfirmed";

/// Whether `entry` carries [`TYPE_UNCONFIRMED`] or [`ENTRY_TYPE_UNCONFIRMED`].
pub fn type_is_unconfirmed(entry: &RemoteEntry) -> bool {
    entry.metadata.contains_key(TYPE_UNCONFIRMED)
        || entry.metadata.contains_key(ENTRY_TYPE_UNCONFIRMED)
}

/// Put [`ENTRY_TYPE_UNCONFIRMED`] on an entry of a provider other than FTP.
pub(crate) fn mark_entry_type_unconfirmed(entry: &mut RemoteEntry) {
    entry
        .metadata
        .insert(ENTRY_TYPE_UNCONFIRMED.to_string(), "1".to_string());
}

fn mark_type_unconfirmed(entry: &mut RemoteEntry, confirmed: bool) {
    if !confirmed {
        entry
            .metadata
            .insert(TYPE_UNCONFIRMED.to_string(), "1".to_string());
    }
}

/// Whether `entry` carries [`SIZE_UNREADABLE`]: its size is a 0 that stands
/// for "unknown", not the size of the file. For the consumers outside this
/// crate (the CLI), which cannot name the marker itself.
pub fn size_is_unreadable(entry: &RemoteEntry) -> bool {
    entry.metadata.contains_key(SIZE_UNREADABLE)
}

fn mark_size_unreadable(entry: &mut RemoteEntry, size_read: bool) {
    if !size_read {
        entry
            .metadata
            .insert(SIZE_UNREADABLE.to_string(), "1".to_string());
    }
}

/// Why a line produced no entry.
///
/// Skip structural lines. A lost entry makes a scan incomplete even if
/// every other entry in the directory was readable.
pub(crate) enum LineProblem {
    /// Not a listing row: skipped, not counted, not reported.
    NotARow,
    /// It had the shape of a row and could not be read: counted and reported.
    Unreadable,
}

/// Read one line, saying which of the three it was.
pub(crate) fn read_listing_line(line: &str, base_path: &str) -> Result<RemoteEntry, LineProblem> {
    // A long header can itself have nine words and pass the Unix parser.
    if is_listing_header(line) {
        return Err(LineProblem::NotARow);
    }
    if let Some(entry) = parse_listing(line, base_path) {
        return Ok(entry);
    }
    if is_dot_row(line) {
        Err(LineProblem::NotARow)
    } else {
        Err(LineProblem::Unreadable)
    }
}

/// Lines a listing carries that are not entries.
///
/// Kept beside the parsers, not in the callers: the legacy caller had three
/// hand-rolled versions of these checks and the provider had none, which is how
/// the two sides came to disagree about what a listing contains.
fn is_listing_header(line: &str) -> bool {
    /// The first word of `ls -l`, which a server that runs `ls` sends in the
    /// language of the system. A unit can follow the number (`total 4.0K`,
    /// `total 8 blocks`).
    const LS_TOTALS: [&str; 22] = [
        "total",
        "totale",
        "totaal",
        "totalt",
        "insgesamt",
        "razem",
        "celkem",
        "итого",
        "всего",
        "合計",
        "总用量",
        "總計",
        "總用量",
        "toplam",
        "합계",
        "yhteensä",
        "összesen",
        "загалом",
        "celkom",
        "σύνολο",
        "ukupno",
        "skupno",
    ];
    let trimmed = line.trim();
    if matches!(trimmed, "" | "." | "..") {
        return true;
    }
    // Block counts and the "Status of ..." heading seen by lftp.
    if trimmed
        .split_once(char::is_whitespace)
        .is_some_and(|(key, rest)| {
            LS_TOTALS.contains(&key.to_lowercase().as_str())
                && rest.split_whitespace().count() <= 2
                && rest.trim().starts_with(|c: char| c.is_ascii_digit())
        })
        || (trimmed.starts_with("Status of ") && trimmed.ends_with(':'))
    {
        return true;
    }
    // A recursive listing announces each directory as `/path/to/dir:`.
    //
    // The absence of whitespace alone is not the test, and relying on it was a
    // false positive with teeth: `/pub/my files:` is an ordinary header and was
    // being counted as a row we failed to read. On its own that was invisible,
    // because an unread count was only logged; now that an all-unreadable
    // listing is refused, an EMPTY directory in a recursive listing would come
    // back as a parse error, since its header is the only line there is. The
    // machinery built to notice unreadable rows would have been the thing that
    // broke reading them.
    //
    // An absolute header is accepted with spaces and all, because no listing
    // row can be confused with it: a Unix row opens with a mode string and a
    // DOS row with a date, and neither can start with a separator. The
    // whitespace-free form stays for relative headers, which have nothing else
    // to distinguish them.
    if trimmed.ends_with(':')
        && (trimmed.starts_with('/') || !trimmed.contains(char::is_whitespace))
    {
        return true;
    }
    false
}

fn is_dot_row(line: &str) -> bool {
    let trimmed = line.trim();
    // The `.` and `..` rows that `LIST -a` adds. They parse as far as the name
    // and are then dropped inside the parsers, so the name has to be recovered
    // the same way the parser would have built it.
    let first = trimmed.split_whitespace().next().unwrap_or("");
    let name_field = if is_dos_date(first) {
        3
    } else {
        unix_size_field(&trimmed.split_whitespace().take(7).collect::<Vec<_>>()) + 4
    };
    matches!(field_tail(trimmed, name_field), Some("." | ".."))
}

/// Read a whole listing, and say what could not be read.
///
/// Both callers used `filter_map`, which drops a `None` with no trace, so a
/// server whose rows we cannot parse produced a short listing and no signal.
/// Returning the count and the first offending row here, rather than leaving
/// each caller to notice for itself, is the same reason the parsers were
/// shared: two callers noticing separately is two callers noticing
/// differently.
pub(crate) struct Listing {
    pub entries: Vec<RemoteEntry>,
    /// Rows that looked like entries and could not be read. Lines that were
    /// never entries (headers, `.`, `..`) are not counted.
    pub unreadable: usize,
    /// Them, verbatim: a report names the first, a lookup searches them all.
    pub unreadable_rows: Vec<String>,
    /// Entries kept with a size of 0 because the field could not be read. They
    /// are NOT dropped: in a delete-enabled sync a file missing from the source
    /// listing makes its counterpart an orphan, so absence is the dangerous
    /// side here and a wrong zero is the lesser one. Counted so the zero is not
    /// silent.
    pub unreadable_sizes: usize,
}

pub(crate) fn read_listing<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    base_path: &str,
) -> Listing {
    read_rows(lines, base_path, read_listing_line)
}

pub(crate) fn read_mlsd_listing<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    base_path: &str,
) -> Listing {
    read_rows(lines, base_path, read_mlsd_line)
}

fn read_rows<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    base_path: &str,
    parse: fn(&str, &str) -> Result<RemoteEntry, LineProblem>,
) -> Listing {
    let mut out = Listing {
        entries: Vec::new(),
        unreadable: 0,
        unreadable_rows: Vec::new(),
        unreadable_sizes: 0,
    };
    for line in lines {
        match parse(line, base_path) {
            Ok(entry) => {
                if entry.metadata.contains_key(SIZE_UNREADABLE) {
                    out.unreadable_sizes += 1;
                }
                out.entries.push(entry);
            }
            Err(LineProblem::NotARow) => {}
            Err(LineProblem::Unreadable) => {
                out.unreadable += 1;
                out.unreadable_rows.push(line.to_string());
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
pub(crate) enum ListingUse<'a> {
    /// A folder about to be deleted: every row or nothing.
    Complete,
    /// The rows that could be read, with a warning. A scan that can delete
    /// asks for the gaps too (`StorageProvider::list_with_gaps`).
    Display,
    /// One name. It is missing unless a row that could not be read holds it.
    Lookup(&'a str),
}

impl Listing {
    pub(crate) fn entries_for(
        self,
        purpose: ListingUse<'_>,
        verb: &str,
    ) -> Result<Vec<RemoteEntry>, String> {
        if self.unreadable > 0 {
            warn_unreadable_rows(&self, verb);
            // No raw server text in errors or UI warnings. A filename can
            // contain "550" or "no such file" and change error classification.
            let message = format!(
                "FTP {verb}: {} unreadable row(s), listing incomplete",
                self.unreadable
            );
            match purpose {
                ListingUse::Display if !self.entries.is_empty() => super::report_warning(message),
                ListingUse::Lookup(name)
                    if self.entries.iter().any(|e| e.name == name)
                        || !(self.entries.is_empty()
                            || self
                                .unreadable_rows
                                .iter()
                                .any(|row| row_may_hold(row, name))) => {}
                _ => return Err(message),
            }
        }
        Ok(self.entries)
    }
}

/// One line per listing, never one per row.
///
/// A recursive walk over a server we cannot parse would otherwise emit a
/// warning for every row of every directory, and a log nobody can read is the
/// same as no log.
pub(crate) fn warn_unreadable_rows(listing: &Listing, context: &str) {
    if let (n, Some(first)) = (listing.unreadable, listing.unreadable_rows.first()) {
        if n > 0 {
            let shape = row_shape(first);
            tracing::warn!(
                "{context}: {n} listing row(s) could not be parsed; first was like: {shape}"
            );
        }
    }
}

/// The form of a row without its content: every letter is `x`, every digit is
/// `0`. Enough to tell which server dialect it is, and no word or number of the
/// row reaches the log.
fn row_shape(row: &str) -> String {
    row.chars()
        .take(200)
        .map(|c| match c {
            c if c.is_numeric() => '0',
            c if c.is_alphanumeric() => 'x',
            c if c.is_control() || !c.is_ascii() => '?',
            c => c,
        })
        .collect()
}

/// Whether an unread row may hold the file `name`: the name stands in it as a
/// whole word, so `txt` is not found in `other.txt`. A space or a punctuation
/// mark ends a word (`C:\dir\a.txt`, `name=a.txt,`, `(a.txt)`), except the
/// three that commonly join the parts of one file name: `.`, `-` and `_`.
fn row_may_hold(row: &str, name: &str) -> bool {
    let edge = |c: Option<char>| {
        c.is_none_or(|c| c.is_whitespace() || (c.is_ascii_punctuation() && !".-_".contains(c)))
    };
    // Every place is tried: `match_indices` skips one that overlaps the last.
    !name.is_empty()
        && row.char_indices().any(|(at, _)| {
            row[at..]
                .strip_prefix(name)
                .is_some_and(|after| edge(after.chars().next()))
                && edge(row[..at].chars().next_back())
        })
}

/// The rows that could not be read, by account, from the listings a scan or a
/// panel took as its picture of the server. Kept in memory, never logged.
static UNREAD_ROWS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, AccountRows>>> =
    std::sync::LazyLock::new(Default::default);

/// Names one session and its transfer workers for as long as one of them lives.
pub(crate) type ListingSession = Arc<()>;

#[derive(Default)]
struct AccountRows {
    /// Folder, then what the last listing of each session left open there, the
    /// latest one last.
    folders: BTreeMap<String, Vec<(Weak<()>, UnreadRows)>>,
    /// A folder as it was asked for, and as the server named it once entered
    /// (`/www` is `/public_html`). The folder it is in is written under its
    /// own server name, so a link that leads elsewhere now takes one entry.
    aliases: BTreeMap<String, String>,
    /// How many listings were recorded: the place of the next one.
    listed: u64,
}

#[derive(Default)]
struct UnreadRows {
    /// In lower case: on some servers `Lost.txt` replaces `lost.txt`.
    rows: Vec<String>,
    /// The names that were read beside them: a row may hold one of these too,
    /// and an entry the caller saw is not a hidden one.
    seen: HashSet<String>,
    /// Its place among the account's listings, for two names of one folder.
    at: u64,
}

impl UnreadRows {
    fn may_hide(&self, name: &str) -> bool {
        if self.rows.is_empty() || self.seen.contains(name) {
            return false;
        }
        let name = name.to_lowercase();
        self.rows.iter().any(|row| row_may_hold(row, &name))
    }
}

/// What follows `folder` in `path`: empty for the folder itself, else from the
/// slash on. `None` when `path` is not in it.
fn within<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    path.strip_prefix(folder.trim_end_matches('/'))
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl AccountRows {
    /// The key of `path`, under the name the server gives its folder. One name
    /// may lead to another (`/www/sub`, `/public_html/sub`, `/storage`).
    fn key(&self, path: &str) -> String {
        let mut path = crate::sync_core::walk_path_key(path);
        // As many links as a server follows: two entries recorded at different
        // times may lead to each other.
        for _ in 0..40 {
            let alias = self
                .aliases
                .iter()
                .filter(|(asked, named)| {
                    within(&path, asked).is_some() && within(&path, named).is_none()
                })
                .max_by_key(|(asked, _)| asked.len());
            let Some((asked, named)) = alias else {
                break;
            };
            path = crate::sync_core::walk_path_key(&format!(
                "{named}/{}",
                within(&path, asked).unwrap_or_default()
            ));
        }
        path
    }

    /// The key of the entry `path` itself: its folder is resolved, its own name
    /// is not, since it may be a link that leads elsewhere now.
    fn entry_key(&self, path: &str) -> String {
        let path = crate::sync_core::walk_path_key(path);
        let (parent, name) = path.rsplit_once('/').unwrap_or_default();
        crate::sync_core::walk_path_key(&format!("{}/{name}", self.key(parent)))
    }

    /// The folder `from` is `to` now: what is recorded in it goes along, with
    /// the links it holds. A link elsewhere still leads to the old name.
    fn move_folder(&mut self, from: &str, to: &str) {
        let moved = |path: &str| match within(path, from) {
            Some(rest) => crate::sync_core::walk_path_key(&format!("{to}/{rest}")),
            None => path.to_string(),
        };
        self.aliases = std::mem::take(&mut self.aliases)
            .into_iter()
            .map(|(asked, named)| match within(&asked, from) {
                Some(_) => (moved(&asked), moved(&named)),
                None => (asked, named),
            })
            .collect();
        self.rekey(moved);
    }

    /// Record every folder under `key` of its name, in the order they were
    /// listed.
    fn rekey(&mut self, key: impl Fn(&str) -> String) {
        for (folder, known) in std::mem::take(&mut self.folders) {
            let listings = self.folders.entry(key(&folder)).or_default();
            listings.extend(known);
            listings.sort_by_key(|(_, unread)| unread.at);
        }
    }

    /// The recorded folders below `folder`, without itself.
    fn below(&self, folder: &str) -> Vec<String> {
        let start = format!("{}/", folder.trim_end_matches('/'));
        self.folders
            .range(start.clone()..)
            .map(|(known, _)| known)
            .take_while(|known| known.starts_with(&start))
            .filter(|known| known.len() > start.len())
            .cloned()
            .collect()
    }

    /// The nearest folder above `path` with a listing `pick` accepts: whether
    /// it is the folder `path` is in, and whether it may hide the way there.
    fn nearest(
        &self,
        path: &str,
        pick: impl Fn(&[(Weak<()>, UnreadRows)]) -> Option<&UnreadRows>,
    ) -> Option<(bool, bool)> {
        let mut path = path;
        let mut direct = true;
        while let Some((folder, name)) = path.rsplit_once('/') {
            let key = if folder.is_empty() { "/" } else { folder };
            if let Some(unread) = self.folders.get(key).and_then(|known| pick(known)) {
                return Some((direct, unread.may_hide(name)));
            }
            if folder.is_empty() {
                break;
            }
            path = folder;
            direct = false;
        }
        None
    }
}

/// Record what the listing of `folder` could not read. A complete listing
/// clears the folder's rows for its own session, and is itself recorded once
/// the account has a folder with gaps: a folder that was listed is known to be
/// there.
pub(crate) fn note_unread_rows(
    account: &str,
    session: &ListingSession,
    folder: &str,
    listing: &Listing,
) {
    let rows = &listing.unreadable_rows;
    let mut unread = UnreadRows::default();
    if !rows.is_empty() {
        unread.rows = rows.iter().map(|row| row.to_lowercase()).collect();
        unread.seen = listing.entries.iter().map(|e| e.name.clone()).collect();
    }
    let session = Arc::downgrade(session);
    let of_another =
        |known: &(Weak<()>, UnreadRows)| !known.0.ptr_eq(&session) && known.0.strong_count() > 0;
    let mut all = UNREAD_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    if rows.is_empty() && all.get(account).is_none_or(|a| a.folders.is_empty()) {
        return;
    }
    let account = all.entry(account.to_string()).or_default();
    account.listed += 1;
    unread.at = account.listed;
    let folder = account.key(folder);
    // What this session knew below a folder this listing may hide is older than
    // the listing: the server may hold another folder there by now.
    if !unread.rows.is_empty() {
        for known in account.below(&folder) {
            let name = within(&known, &folder).and_then(|rest| rest.split('/').nth(1));
            if name.is_some_and(|name| unread.may_hide(name)) {
                if let Some(listings) = account.folders.get_mut(&known) {
                    listings.retain(of_another);
                    if listings.is_empty() {
                        account.folders.remove(&known);
                    }
                }
            }
        }
    }
    let listings = account.folders.entry(folder).or_default();
    listings.retain(of_another);
    listings.push((session, unread));
}

/// Record that the server calls the folder entered as `asked` `named`, so a
/// listing taken under one name answers for an upload under the other.
pub(crate) fn note_folder_name(account: &str, asked: &str, named: &str) {
    // `a/..` is not the folder above `a` when `a` is a link.
    if asked.split('/').any(|segment| segment == "..") {
        return;
    }
    let named = crate::sync_core::walk_path_key(named);
    let mut all = UNREAD_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    let known = all.get(account);
    let asked = crate::sync_core::walk_path_key(asked);
    if known.map_or(asked == named, |known| known.key(&asked) == named) {
        return;
    }
    let account = all.entry(account.to_string()).or_default();
    let asked = account.entry_key(&asked);
    let led_elsewhere = account.aliases.remove(&asked).is_some();
    // The server says `named` is the folder's own name: a link once recorded
    // there, or above it, is gone.
    account
        .aliases
        .retain(|link, _| within(&named, link).is_none());
    if asked != named {
        // What was recorded in it before it was known for a link moves with it.
        if !led_elsewhere && asked != "/" {
            let below: Vec<String> = account
                .aliases
                .keys()
                .filter(|link| within(link, &asked).is_some())
                .cloned()
                .collect();
            for link in below {
                if let Some(target) = account.aliases.remove(&link) {
                    let rest = within(&link, &asked).unwrap_or_default();
                    let link = crate::sync_core::walk_path_key(&format!("{named}/{rest}"));
                    account.aliases.entry(link).or_insert(target);
                }
            }
        }
        account.aliases.insert(asked, named);
    }
    let aliases = std::mem::take(&mut account.aliases);
    let names = AccountRows {
        aliases,
        ..AccountRows::default()
    };
    account.rekey(|folder| names.key(folder));
    account.aliases = names.aliases;
}

/// The server renamed `from` to `to`, which was free: the rows read in a folder
/// go with it.
pub(crate) fn note_renamed(account: &str, from: &str, to: &str) {
    let mut all = UNREAD_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(account) = all.get_mut(account) else {
        return;
    };
    let (from, to) = (account.entry_key(from), account.entry_key(to));
    if from == to {
        return;
    }
    // What was there under the new name before is gone.
    account
        .aliases
        .retain(|link, _| within(link, &to).is_none());
    account
        .folders
        .retain(|folder, _| within(folder, &to).is_none());
    account.move_folder(&from, &to);
}

/// The server removed `folder`, which it does only when it is empty: no row
/// read there before says anything about a new folder of that name.
pub(crate) fn forget_folder(account: &str, folder: &str) {
    let mut all = UNREAD_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(account) = all.get_mut(account) {
        let folder = account.key(folder);
        for gone in account.below(&folder).into_iter().chain([folder]) {
            account.folders.remove(&gone);
        }
    }
}

/// Whether `path`, or a folder above it that was not listed, may be in a row
/// the last listing could not read. The session's own listing decides: another
/// one that read the row does not tell this session what is there. Where it has
/// none (a session built apart from the one that listed), the latest does.
pub(crate) fn may_be_in_an_unread_row(account: &str, session: &ListingSession, path: &str) -> bool {
    let all = UNREAD_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(account) = all.get(account) else {
        return false;
    };
    let path = account.key(path);
    let session = Arc::downgrade(session);
    let own = account.nearest(&path, |known| {
        let own = known.iter().rev().find(|known| known.0.ptr_eq(&session));
        own.map(|(_, unread)| unread)
    });
    match own {
        Some((_, true)) => true,
        Some((true, false)) => false,
        _ => account
            .nearest(&path, |known| known.last().map(|(_, unread)| unread))
            .is_some_and(|(_, hidden)| hidden),
    }
}

/// The leading date of a DOS-style listing row as `(year, month, day)` text:
/// `MM-DD-YY`, `MM-DD-YYYY`, or the `YYYY-MM-DD` some Windows servers write.
/// Only the shape is checked, all digits.
fn dos_date_fields(token: &str) -> Option<(&str, &str, &str)> {
    let fields: Vec<&str> = token.split('-').collect();
    let (year, month, day) = match fields[..] {
        [year, month, day] if year.len() == 4 => (year, month, day),
        [month, day, year] if year.len() == 2 || year.len() == 4 => (year, month, day),
        _ => return None,
    };
    let digits = |f: &str| f.bytes().all(|b| b.is_ascii_digit());
    (month.len() == 2 && day.len() == 2 && [year, month, day].into_iter().all(digits))
        .then_some((year, month, day))
}

/// Whether a listing row opens with the date of a DOS-style row.
pub(crate) fn is_dos_date(token: &str) -> bool {
    dos_date_fields(token).is_some()
}

pub(crate) fn join_remote_path(base_path: &str, name: &str) -> String {
    if name.starts_with('/') {
        return name.to_string();
    }

    let trimmed_base = base_path.trim_end_matches('/');
    if trimmed_base.is_empty() {
        format!("/{}", name.trim_start_matches('/'))
    } else {
        format!("{}/{}", trimmed_base, name.trim_start_matches('/'))
    }
}

pub(crate) fn normalize_mlsd_name(name: &str) -> String {
    let trimmed = name.trim_end_matches('/');
    std::path::Path::new(trimmed)
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| name.to_string())
}

// Rumpus and Stingray omit the owner and group. Require their distinctive
// marker or repeated byte count and a month. HostedFTP also has a zero
// link count, but keeps both owner and group.
fn unix_size_field(parts: &[&str]) -> usize {
    match parts {
        [mode, "folder", "0", month, ..]
            if mode.starts_with('d') && month_number(month).is_some() =>
        {
            2
        }
        [mode, "0", a, b, month, ..]
            if mode.starts_with('-')
                && a == b
                && a.parse::<u64>().is_ok()
                && month_number(month).is_some() =>
        {
            3
        }
        _ => 4,
    }
}

/// Parse Unix-style listing (ls -l format)
pub(crate) fn parse_unix_listing(
    line: &str,
    base_path: &str,
    now: NaiveDateTime,
) -> Option<RemoteEntry> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let size_field = unix_size_field(&parts);
    let name_field = size_field + 4;
    if parts.len() < name_field {
        return None;
    }

    let permissions = parts[0];
    let is_dir = permissions.starts_with('d');
    let is_symlink = permissions.starts_with('l');

    // Get size (might be in different position depending on format)
    let (size, size_read) = read_size(parts[size_field]);
    let date = &parts[size_field + 1..name_field];
    let modified = unix_list_date(date[0], date[1], date[2], now);
    if size_field != 4 && modified.is_none() {
        return None;
    }

    // Sliced from the original line rather than rejoined from tokens, so a
    // name containing runs of spaces keeps them.
    let name = match field_tail(line, name_field) {
        Some(name) => name.to_string(),
        // Only spaces after the date: a name of spaces, which begins one
        // separator after the time or the year, as `ls -l` writes the row.
        // The date has to read as one, or this is another row.
        None if modified.is_some() => name_of_spaces(line, name_field - 1)?,
        None => return None,
    };

    // Handle symlinks (name -> target)
    let (actual_name, link_target) = if is_symlink && name.contains(" -> ") {
        let parts: Vec<&str> = name.splitn(2, " -> ").collect();
        (
            parts[0].to_string(),
            Some(parts.get(1).unwrap_or(&"").to_string()),
        )
    } else {
        (name, None)
    };

    // Skip . and .. entries
    if actual_name == "." || actual_name == ".." {
        return None;
    }

    let path = join_remote_path(base_path, &actual_name);

    let mut entry = RemoteEntry {
        name: actual_name,
        path,
        is_dir,
        size,
        modified: modified.or_else(|| Some(date.join(" "))),
        permissions: Some(permissions.to_string()),
        owner: (size_field == 4).then(|| parts[2].to_string()),
        group: (size_field == 4).then(|| parts[3].to_string()),
        is_symlink,
        link_target,
        mime_type: None,
        metadata: Default::default(),
    };
    mark_size_unreadable(&mut entry, size_read);
    mark_type_unconfirmed(
        &mut entry,
        matches!(permissions.chars().next(), Some('-' | 'd' | 'l')),
    );
    Some(entry)
}

/// The name of spaces that ends a Unix row after its date: what follows
/// the one separator after the time or the year.
fn name_of_spaces(line: &str, last_date_field: usize) -> Option<String> {
    let start = field_start(line, last_date_field)?;
    let end = line[start..]
        .find(char::is_whitespace)
        .map_or(line.len(), |len| start + len);
    let mut rest = line[end..].trim_end_matches(['\r', '\n']).chars();
    rest.next()?;
    Some(rest.as_str().to_string()).filter(|name| !name.is_empty())
}

/// Parse DOS-style listing (Windows FTP servers)
pub(crate) fn parse_dos_listing(line: &str, base_path: &str) -> Option<RemoteEntry> {
    // DOS format: 01-23-24  10:30AM       <DIR>          folder_name
    // Or:         01-23-24  10:30AM           12345      file.txt

    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }

    // A DOS row always opens with a `MM-DD-YY[YY]` or `YYYY-MM-DD` date.
    // Requiring the shape keeps this parser from resurrecting a Unix line that
    // parse_unix_listing already rejected (e.g. the "." / ".." rows that
    // `LIST -a` adds): a Unix permissions field never looks like a date.
    if !is_dos_date(parts[0]) {
        return None;
    }

    // In the DOS format parts[2] is always either "<DIR>" or the numeric
    // size. Requiring that alone is NOT enough: on a server that renders
    // owner/group as numeric ids (vsftpd's default text_userdb_names=NO)
    // the Unix "." row `drwxr-xr-x 2 1001 1001 4096 Jul 21 09:41 .` has a
    // numeric parts[2] (the uid) and would otherwise become a bogus file
    // named "1001 4096 Jul 21 09:41 ." that recursive delete then DELEs,
    // which the server answers with `550 Delete operation failed`.
    let is_dir = parts[2] == "<DIR>";
    let mut size_read = true;
    let size: u64 = if is_dir {
        0
    } else {
        // Until the dispatcher landed, this rejection was the only thing
        // keeping Unix rows out of the DOS parser: a `.` row from a server
        // rendering numeric uids has a numeric `parts[2]` and was accepted as a
        // bogus DOS file, which recursive delete then tried to DELE. The
        // dispatch now decides on `is_dos_date`, so a Unix row cannot arrive
        // here and the strict check is no longer holding that door shut.
        let token = parts[2];
        let (value, read) = if let Some((head, tail)) = token.split_once(',') {
            if (1..=3).contains(&head.len())
                && head.bytes().all(|b| b.is_ascii_digit())
                && tail
                    .split(',')
                    .all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
            {
                read_size(&token.replace(',', ""))
            } else {
                (0, false)
            }
        } else {
            read_size(token)
        };
        size_read = read;
        value
    };
    let name = field_tail(line, 3)?.to_string();

    // Skip . and .. entries
    if name == "." || name == ".." {
        return None;
    }

    let path = join_remote_path(base_path, &name);

    let modified =
        dos_list_date(parts[0], parts[1]).or_else(|| Some(format!("{} {}", parts[0], parts[1])));

    let mut entry = RemoteEntry {
        name,
        path,
        is_dir,
        size,
        modified,
        permissions: None,
        owner: None,
        group: None,
        is_symlink: false,
        link_target: None,
        mime_type: None,
        metadata: Default::default(),
    };
    mark_size_unreadable(&mut entry, size_read);
    // The field is the type and the size at once: `<DIR>` or a number. Any
    // other text confirms neither a folder nor a regular file, so the row
    // stays in the listing but cannot serve as proof that a file is there.
    mark_type_unconfirmed(&mut entry, is_dir || size_read);
    Some(entry)
}

/// A `LIST` date as the server gave it, with no precision it did not give:
/// `YYYY-MM-DD HH:MM` for a time, `YYYY-MM-DD` for a date alone.
///
/// A `LIST` time is the server's local time and carries no zone, so it is not
/// an instant: [`crate::parse_remote_mtime`] reads only stamps with seconds and
/// refuses these on purpose. That keeps a `LIST` date out of every comparison
/// and out of the mtime written on a download, where read as UTC it would be
/// wrong by the server's offset and still look exact. It serves display and
/// ordering, which is all a zoneless minute can serve.
fn list_date_text(date: NaiveDate, time: Option<NaiveTime>) -> String {
    match time {
        Some(t) => format!("{} {}", date.format("%Y-%m-%d"), t.format("%H:%M")),
        None => date.format("%Y-%m-%d").to_string(),
    }
}

fn month_number(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let lower = name.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| *m == lower)
        .map(|i| i as u32 + 1)
}

/// The Unix `ls -l` date: `Sep 24 19:41` or `Sep 24  2025`.
///
/// `ls` prints the time instead of the year for a file changed in the last six
/// months, so a date without a year is the most recent one that is not in the
/// future. A day of slack absorbs the server being ahead of this clock (zones
/// included); beyond it the date belongs to the year before. `None` when a
/// field does not read (a localized month name, for one), and the caller keeps
/// the raw text.
fn unix_list_date(
    month: &str,
    day: &str,
    time_or_year: &str,
    now: NaiveDateTime,
) -> Option<String> {
    let month = month_number(month)?;
    let day: u32 = day.parse().ok()?;
    if let Some((h, m)) = time_or_year.split_once(':') {
        let time = NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, 0)?;
        let latest = now + chrono::Duration::days(1);
        // The year that puts the date nearest to now, up to a day ahead: the
        // next year too, for a server east of us just past New Year.
        let date = [now.year() + 1, now.year(), now.year() - 1]
            .into_iter()
            .filter_map(|year| NaiveDate::from_ymd_opt(year, month, day))
            .find(|date| date.and_time(time) <= latest)?;
        Some(list_date_text(date, Some(time)))
    } else {
        let year: i32 = time_or_year.parse().ok()?;
        Some(list_date_text(
            NaiveDate::from_ymd_opt(year, month, day)?,
            None,
        ))
    }
}

/// The DOS date and time: `09-24-26  07:41PM` (also a 4-digit year and a
/// 24-hour time, or the year first). A 2-digit year below 70 is in the 2000s,
/// as IIS means it.
fn dos_list_date(date: &str, time: &str) -> Option<String> {
    let (year_field, month, day) = dos_date_fields(date)?;
    let (month, day): (u32, u32) = (month.parse().ok()?, day.parse().ok()?);
    let year: i32 = year_field.parse().ok()?;
    let year = match (year_field.len(), year) {
        (2, y) if y < 70 => 2000 + y,
        (2, y) => 1900 + y,
        (_, y) => y,
    };
    let upper = time.to_ascii_uppercase();
    let (clock, meridiem) = match (upper.strip_suffix("AM"), upper.strip_suffix("PM")) {
        (Some(c), _) => (c.to_string(), Some(false)),
        (_, Some(c)) => (c.to_string(), Some(true)),
        _ => (upper.clone(), None),
    };
    let (h, m) = clock.split_once(':')?;
    let (mut hour, minute): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    if let Some(pm) = meridiem {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = match (hour, pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, true) => h + 12,
            (h, false) => h,
        };
    }
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    Some(list_date_text(
        NaiveDate::from_ymd_opt(year, month, day)?,
        Some(time),
    ))
}

/// suppaftp trims the MLST reply line, and with it the spaces a name ends
/// with: the reply about `/a ` names `/a`, another file. The entry is the
/// one asked for, so it takes back the name asked when that is all it lost.
/// A name of spaces is lost whole, and the reply about `/x/   ` names `/x/`,
/// its folder: the entry takes the name and the path asked.
pub(crate) fn name_as_asked(entry: &mut RemoteEntry, asked: &str) {
    let asked = asked.trim_end_matches('/');
    let Some(asked_name) = asked.rsplit('/').next() else {
        return;
    };
    if asked_name == entry.name {
        return;
    }
    if asked_name.trim_end() == entry.name {
        if let Some(parent) = entry.path.strip_suffix(entry.name.as_str()) {
            entry.path = format!("{parent}{asked_name}");
            entry.name = asked_name.to_string();
        }
    } else if !asked_name.is_empty() && asked_name.trim().is_empty() {
        let parent = &asked[..asked.len() - asked_name.len()];
        entry.path = join_remote_path(parent, asked_name);
        entry.name = asked_name.to_string();
    }
}

/// Parse MLSD/MLST line (RFC 3659 machine-readable format)
/// Format: "fact1=val1;fact2=val2; filename"
pub(crate) fn parse_mlsd_entry(line: &str, base_path: &str) -> Option<RemoteEntry> {
    read_mlsd_line(line, base_path).ok()
}

fn read_mlsd_line(line: &str, base_path: &str) -> Result<RemoteEntry, LineProblem> {
    // With no facts, the initial separator is followed by a legal filename,
    // even if that name resembles a LIST heading.
    let without_facts = line.starts_with([' ', '\t']) && line.len() > 1;
    if !without_facts && is_listing_header(line) {
        return Err(LineProblem::NotARow);
    }
    // Some servers use a tab in place of the single RFC 3659 space.
    let (facts_str, name) = line.split_once([' ', '\t']).unwrap_or((line, ""));
    // The name is all that follows that one space (RFC 3659 7.2), its own
    // spaces included; suppaftp hands the line without its CRLF.
    let raw_name = name;
    let name = normalize_mlsd_name(raw_name);

    if name == "." || name == ".." {
        return Err(LineProblem::NotARow);
    }

    let mut is_dir = false;
    let mut is_symlink = false;
    let mut link_target = None;
    let mut type_confirmed = false;
    let mut size: u64 = 0;
    // A file whose facts carry no size says nothing about it (RFC 3659 makes
    // every fact optional): the 0 is unknown, not empty.
    let mut size_read = false;
    let mut modified: Option<String> = None;
    let mut permissions: Option<String> = None;
    let mut owner: Option<String> = None;
    let mut group: Option<String> = None;

    let mut facts_read = 0;
    let mut unknown_facts = false;
    for fact in facts_str.split(';') {
        let fact = fact.trim();
        if fact.is_empty() {
            continue;
        }
        let (key, value) = match fact.split_once('=') {
            Some((k, v)) if !k.is_empty() => (k.to_lowercase(), v),
            _ => {
                unknown_facts = true;
                continue;
            }
        };
        facts_read += 1;

        match key.as_str() {
            "type" => {
                let v_lower = value.to_lowercase();
                if matches!(v_lower.as_str(), "cdir" | "pdir") {
                    return Err(LineProblem::NotARow);
                }
                is_dir = v_lower == "dir";
                // ProFTPD FactsOptions UseSlink embeds the case-sensitive target.
                link_target = value.split_once(':')
                    .filter(|(kind, target)| kind.eq_ignore_ascii_case("os.unix=slink") && !target.is_empty())
                    .map(|(_, target)| target.to_string());
                is_symlink = link_target.is_some() || v_lower == "os.unix=symlink" || v_lower == "os.unix=slink";
                type_confirmed = is_dir || is_symlink || v_lower == "file";
            }
            "size" | "sizd" => {
                let (parsed, read) = read_size(value);
                size = parsed;
                size_read = read;
            }
            "modify" if value.is_ascii() => {
                // YYYYMMDDHHMMSS[.sss] → format nicely
                modified = Some(format_mlsd_time(value));
            }
            "unix.mode" => {
                permissions = Some(value.to_string());
            }
            "unix.owner" | "unix.uid" => {
                owner = Some(value.to_string());
            }
            "unix.group" | "unix.gid" => {
                group = Some(value.to_string());
            }
            "perm"
                // MLSD perm facts (e.g. "rwcedf") - store as metadata
                if permissions.is_none() => {
                    permissions = Some(value.to_string());
                }
            _ => {}
        }
    }

    // Text with no fact at all is a message, not a row. One odd fact next to
    // readable ones does not hide the file.
    if raw_name.is_empty() || (unknown_facts && facts_read == 0) {
        return Err(LineProblem::Unreadable);
    }

    let path = join_remote_path(base_path, raw_name);

    let mut entry = RemoteEntry {
        name,
        path,
        is_dir,
        size,
        modified,
        permissions,
        owner,
        group,
        is_symlink,
        link_target,
        mime_type: None,
        metadata: Default::default(),
    };
    mark_size_unreadable(&mut entry, size_read || is_dir);
    mark_type_unconfirmed(&mut entry, type_confirmed);
    Ok(entry)
}

/// Format MLSD timestamp (YYYYMMDDHHMMSS) to readable form.
/// Appends 'Z' suffix because MLSD timestamps are always UTC per RFC 3659.
pub(crate) fn format_mlsd_time(ts: &str) -> String {
    if ts.len() >= 14 {
        format!(
            "{}-{}-{} {}:{}:{}Z",
            &ts[0..4],
            &ts[4..6],
            &ts[6..8],
            &ts[8..10],
            &ts[10..12],
            &ts[12..14]
        )
    } else if ts.len() >= 8 {
        format!("{}-{}-{}", &ts[0..4], &ts[4..6], &ts[6..8])
    } else {
        ts.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harmless_listing_lines_do_not_make_a_walk_incomplete() {
        let list = read_listing(
            [
                "",
                "  ",
                "total 8",
                "Total 0",
                "TOTAL\t42",
                "Status of /pub:",
                "/a very long path that could look like a file:",
                "subdir:",
                ".",
                "..",
                "drwxr-xr-x 2 u g 0 May 01 2024 .",
                "drwxr-xr-x 2 u g 0 May 01 2024 ..",
                "2026-09-24 19:41 <DIR> ..",
                "01-23-24 10:30AM <DIR> .",
                "-rw-r--r-- 1 u g 3 Jan 01 2024 notes:",
            ],
            "/",
        );
        let mlsd = read_mlsd_listing(
            [
                "",
                "total 0",
                ".",
                "..",
                "type=dir; .",
                "type=dir; ..",
                "TyPe=Cdir; /pub",
                "TYPE=pDir; /",
                "type=cdir;",
                "type=file;size=3;x.type=cdir; notes:",
            ],
            "/",
        );
        let names = read_mlsd_listing([" total 0", " notes:", "   "], "/");
        assert_eq!(names.entries.len(), 3);
        for listing in [list, mlsd] {
            let entries = listing.entries_for(ListingUse::Complete, "FTP").unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "notes:");
        }
    }

    /// The first row of `ls -l` in the language and the unit of the server is
    /// not a file, and a fact we do not know does not hide the file it is on.
    #[test]
    fn a_translated_total_and_an_odd_fact_lose_no_file() {
        for total in [
            "total 4.0K",
            "totale 8",
            "insgesamt 1,2M",
            "итого 8",
            "总用量 8",
            "toplam 8",
            "total 12 KB",
        ] {
            let listing = read_listing([total, "-rw-r--r-- 1 u g 3 Jan 01 2024 a"], "/");
            let entries = listing.entries_for(ListingUse::Complete, "LIST").unwrap();
            assert_eq!(entries.len(), 1, "{total}");
        }
        for lost in ["total file.txt", "total 8 of my files", "photo 12"] {
            assert_eq!(read_listing([lost], "/").unreadable, 1, "{lost}");
        }
        let odd = read_mlsd_listing(["type=file;size=3;hidden; a b"], "/");
        assert_eq!(odd.unreadable, 0);
        assert_eq!(
            (odd.entries[0].name.as_str(), odd.entries[0].size),
            ("a b", 3)
        );
    }

    /// The log says how a row is made, never what it says.
    #[test]
    fn the_logged_shape_of_a_row_holds_none_of_its_text() {
        assert_eq!(
            row_shape("-rw-r--r-- 7 payroll-2026.xlsx\tpass: Zè1\u{1b}[0m"),
            "-xx-x--x-- 0 xxxxxxx-0000.xxxx?xxxx: xx0?[0x"
        );
    }

    /// Another session of the account that did read the row does not free the
    /// name for the one that could not; its own next listing does.
    #[test]
    fn another_sessions_listing_does_not_free_a_name() {
        const ACCOUNT: &str = "two-sessions@example.test:21";
        let (first, second) = (ListingSession::default(), ListingSession::default());
        let note = |session: &ListingSession, rows: &[&str]| {
            let listing = read_mlsd_listing(rows.iter().copied(), "/docs");
            note_unread_rows(ACCOUNT, session, "/docs", &listing);
        };
        let held =
            |session: &ListingSession| may_be_in_an_unread_row(ACCOUNT, session, "/docs/lost.txt");
        note(&first, &["type=file; a.txt", "broken lost.txt"]);
        assert!(held(&first) && held(&second), "the only listing there is");
        note(&second, &["type=file; a.txt", "type=file; lost.txt"]);
        assert!(held(&first) && !held(&second));
        assert!(!held(&ListingSession::default()), "the latest listing");
        note(&first, &["type=file; a.txt"]);
        assert!(!held(&first));
    }

    /// A folder entered as `/www` that the server calls `/public_html` is one
    /// folder, whichever name the listing and the upload use.
    #[test]
    fn a_renamed_folder_takes_its_unread_rows_along() {
        const ACCOUNT: &str = "renamed@example.test:21";
        let session = ListingSession::default();
        let note = |folder: &str, rows: &[&str]| {
            let listing = read_mlsd_listing(rows.iter().copied(), folder);
            note_unread_rows(ACCOUNT, &session, folder, &listing);
        };
        let held = |path: &str| may_be_in_an_unread_row(ACCOUNT, &session, path);
        note("/old", &["broken lost.txt"]);
        note("/old/sub", &["broken deep.txt"]);
        note("/new", &["broken before.txt"]);
        note_folder_name(ACCOUNT, "/link", "/old");
        note_renamed(ACCOUNT, "/old", "/new");
        assert!(held("/new/lost.txt") && held("/new/sub/deep.txt"));
        assert!(!held("/old/lost.txt") && !held("/old/sub/deep.txt"));
        assert!(!held("/new/before.txt"), "the folder there before is gone");
        assert!(!held("/newer/lost.txt"));
        // The link still leads to `/old`, where another folder may be made.
        note("/old", &["broken fresh.txt"]);
        assert!(held("/link/fresh.txt") && !held("/link/lost.txt"));

        // Renaming a link moves the link, not the folder it leads to.
        note_folder_name(ACCOUNT, "/shortcut", "/new");
        note_renamed(ACCOUNT, "/shortcut", "/other");
        assert!(held("/other/lost.txt") && held("/new/lost.txt"));
        assert!(!held("/shortcut/lost.txt"));
    }

    #[test]
    fn a_folder_with_two_names_is_one_in_the_record() {
        const ACCOUNT: &str = "two-names@example.test:21";
        let session = ListingSession::default();
        let note = |folder: &str, rows: &[&str]| {
            let listing = read_mlsd_listing(rows.iter().copied(), folder);
            note_unread_rows(ACCOUNT, &session, folder, &listing);
        };
        let held = |path: &str| may_be_in_an_unread_row(ACCOUNT, &session, path);
        note("/www/sub", &["broken lost.txt"]);
        note_folder_name(ACCOUNT, "/www", "/public_html");
        for path in ["/www/sub/lost.txt", "/public_html/sub/lost.txt"] {
            assert!(held(path), "{path}");
        }
        assert!(!held("/wwwx/sub/lost.txt"));
        note("/public_html/sub", &[]);
        assert!(!held("/www/sub/lost.txt"), "listed again by its other name");

        // A link inside a folder that has two names itself.
        note("/public_html/link", &["broken lost.txt"]);
        note_folder_name(ACCOUNT, "/www/link", "/storage");
        for folder in ["/www/link", "/public_html/link", "/storage"] {
            assert!(held(&format!("{folder}/lost.txt")), "{folder}");
        }
        // Links that lead elsewhere now: the folder one led to keeps its name.
        note_folder_name(ACCOUNT, "/www/link", "/newer");
        assert!(held("/storage/lost.txt") && !held("/public_html/link/lost.txt"));
        note_folder_name(ACCOUNT, "/www", "/new");
        note("/new", &["broken fresh.txt"]);
        assert!(held("/www/fresh.txt") && !held("/public_html/fresh.txt"));
        // A link in the folder the first one led to is not in the new one.
        note("/new/link", &["broken lost.txt"]);
        assert!(held("/www/link/lost.txt"));

        // The link inside is known under the other name first, or before the
        // one above it.
        for (first, second) in [
            (("/w1", "/p1"), ("/p1/sub", "/s1")),
            (("/w1/sub", "/s1"), ("/w1", "/p1")),
        ] {
            let of = |path: &str, case: &str| path.replace('1', case);
            let case = if first.0 == "/w1" { "2" } else { "3" };
            for (asked, named) in [first, second] {
                note_folder_name(ACCOUNT, &of(asked, case), &of(named, case));
            }
            note(&of("/s1", case), &["broken lost.txt"]);
            for folder in ["/w1/sub", "/p1/sub", "/s1"] {
                let path = of(&format!("{folder}/lost.txt"), case);
                assert!(held(&path), "{path}");
            }
            // The outer link leads elsewhere: the inner one was in the old folder.
            note_folder_name(ACCOUNT, &of("/w1", case), &of("/n1", case));
            note(&of("/n1/sub", case), &["broken fresh.txt"]);
            assert!(held(&of("/w1/sub/fresh.txt", case)));
            assert!(held(&of("/p1/sub/lost.txt", case)));
        }

        // Two entries that lead to each other end.
        note_folder_name(ACCOUNT, "/n9/x", "/q9/x");
        note_folder_name(ACCOUNT, "/q9", "/n9");
        assert!(!held("/q9/x/free.txt"));

        // Both names listed before they are known for one: the later one counts.
        for (asked, named) in [("/a1", "/b1"), ("/b2", "/a2")] {
            let (first, second) = if asked == "/a1" {
                (named, asked)
            } else {
                (asked, named)
            };
            note(first, &["type=file; a.txt", "broken other.txt"]);
            note(second, &["type=file; a.txt", "broken lost.txt"]);
            note_folder_name(ACCOUNT, asked, named);
            for folder in [asked, named] {
                assert!(held(&format!("{folder}/lost.txt")), "{folder}");
                assert!(!held(&format!("{folder}/other.txt")), "{folder}");
            }
        }

        // A name that is the start of the server's own is not read twice.
        note_folder_name(ACCOUNT, "/data", "/data/one");
        note("/data/one", &["broken lost.txt"]);
        assert!(held("/data/one/lost.txt") && held("/data/lost.txt"));
    }

    /// A server may take `Lost.txt` for `lost.txt`, and a row may hold a
    /// Windows path.
    #[test]
    fn a_hidden_name_is_found_in_any_case_and_after_a_backslash() {
        const ACCOUNT: &str = "any-case@example.test:21";
        let session = ListingSession::default();
        let rows = ["type=file; Read.txt", "broken C:\\dir\\LOST.txt read.txt"];
        note_unread_rows(ACCOUNT, &session, "/", &read_mlsd_listing(rows, "/"));
        let held = |path: &str| may_be_in_an_unread_row(ACCOUNT, &session, path);
        assert!(held("/lost.txt") && held("/LOST.txt"));
        assert!(!held("/Read.txt") && !held("/ost.txt"));
    }

    /// A folder listed before its parent stopped showing it may be another
    /// folder by now: its old listing says nothing until it is listed again.
    #[test]
    fn an_older_listing_does_not_answer_for_a_folder_its_parent_may_hide() {
        const ACCOUNT: &str = "older-listing@example.test:21";
        let session = ListingSession::default();
        let note = |folder: &str, rows: &[&str]| {
            note_unread_rows(
                ACCOUNT,
                &session,
                folder,
                &read_mlsd_listing(rows.iter().copied(), folder),
            )
        };
        let held = |path: &str| may_be_in_an_unread_row(ACCOUNT, &session, path);
        note("/gaps", &["broken"]);
        for folder in ["/x", "/x/d", "/xy"] {
            note(folder, &[]);
        }
        assert!(!held("/x/f.txt") && !held("/x/d/f.txt"));

        note("/", &["type=file; a.txt", "broken x"]);
        assert!(held("/x/f.txt") && held("/x/d/f.txt"));
        assert!(!held("/xy/f.txt") && !held("/a.txt"));

        note("/x", &[]);
        assert!(!held("/x/f.txt"), "listed again after its parent");
    }

    #[test]
    fn unreadable_rows_never_prove_absence() {
        for (verb, rows) in [
            (
                "LIST",
                read_listing(
                    ["-rw-r--r-- 1 u g 3 Jan 01 2024 good", "550 no such file"],
                    "/",
                ),
            ),
            (
                "MLSD",
                read_mlsd_listing(
                    ["type=file;size=3; good", "550 no such file", "type=file;"],
                    "/",
                ),
            ),
        ] {
            assert_eq!(rows.entries.len(), 1);
            assert_eq!(rows.entries[0].name, "good");
            let message = rows.entries_for(ListingUse::Complete, verb).unwrap_err();
            assert!(message.contains("incomplete") && !message.contains("550"));
        }
        let probe = || read_mlsd_listing(["type=file; good", "broken lost.txt"], "/");
        assert!(probe()
            .entries_for(ListingUse::Lookup("lost.txt"), "MLSD")
            .is_err());
        // A new file can be created next to a row that does not name it.
        assert!(probe()
            .entries_for(ListingUse::Lookup("new.txt"), "MLSD")
            .is_ok());
        // Nor one whose name is only a piece of the unread one.
        for piece in ["txt", "lost", "ost.txt"] {
            let found = probe().entries_for(ListingUse::Lookup(piece), "MLSD");
            assert!(found.is_ok(), "{piece}");
        }
        // Each kind of mark that can stand beside a whole name.
        for row in [
            r"C:\dir\lost.txt",
            "/dir/lost.txt",
            "name=lost.txt, 3",
            "[lost.txt]",
            "(lost.txt)",
            "\"lost.txt\"",
            "3:lost.txt;",
        ] {
            assert!(row_may_hold(row, "lost.txt"), "{row}");
        }
        for row in ["old-lost.txt", "my_lost.txt", "a.lost.txt", "lost.txt.bak"] {
            assert!(!row_may_hold(row, "lost.txt"), "{row}");
        }
        // A piece that overlaps the whole name does not hide it.
        assert!(row_may_hold("broken ax x x", "x x"));
        assert!(!row_may_hold("broken ax xx", "x x"));
        assert!(probe()
            .entries_for(ListingUse::Lookup("good"), "MLSD")
            .is_ok());
        assert!(read_mlsd_listing(["broken"], "/")
            .entries_for(ListingUse::Display, "MLSD")
            .is_err());
    }

    #[test]
    fn compact_rumpus_rows_keep_the_whole_name() {
        let rows = read_listing(
            [
                "drwxr-xr-x folder 0 Oct 18 13:02 Photos",
                "drwxr-xr-x folder 0 Oct 18 13:02 ..",
                "-rw-r--r-- 0 589878 589878 Oct 15 13:03 WebDAV  SS.bmp",
                "-r-------- 0 user group 65222236 Feb 24 00:39 RegularFile",
            ],
            "/pub",
        );
        assert_eq!(rows.unreadable, 0);
        assert_eq!(rows.entries.len(), 3);
        assert!(rows.entries[0].is_dir);
        assert_eq!(rows.entries[0].path, "/pub/Photos");
        assert_eq!(rows.entries[1].path, "/pub/WebDAV  SS.bmp");
        assert_eq!(rows.entries[1].size, 589878);
        assert!(rows.entries[1].owner.is_none() && rows.entries[1].group.is_none());
        assert_eq!(rows.entries[2].size, 65222236);
    }

    #[test]
    fn dos_sizes_accept_only_complete_thousands_groups() {
        for (token, size) in [("9,730", 9730), ("123,456,789", 123456789)] {
            let e = parse_listing(&format!("2002-09-02 19:06 {token} file"), "/").unwrap();
            assert_eq!(e.size, size);
            assert!(!size_is_unreadable(&e) && !type_is_unconfirmed(&e));
        }
        for token in [
            ",123",
            "12,34",
            "1234,567",
            "1,23a",
            "1,,234",
            "18,446,744,073,709,551,616",
        ] {
            let e = parse_listing(&format!("2002-09-02 19:06 {token} file"), "/").unwrap();
            assert!(size_is_unreadable(&e) && type_is_unconfirmed(&e));
        }
    }

    #[test]
    fn mlsd_accepts_a_tab_separator_without_trimming_the_name() {
        for (tail, name) in [
            ("\tclip", "clip"),
            ("\tclip  one", "clip  one"),
            (" \tclip", "\tclip"),
        ] {
            let e = parse_mlsd_entry(&format!("type=file;size=7;{tail}"), "/pub").unwrap();
            assert_eq!(e.path, format!("/pub/{name}"));
            assert_eq!(e.size, 7);
        }
    }

    #[test]
    fn mlsd_recognises_proftpd_use_slink() {
        let e = parse_mlsd_entry("type=OS.unix=slink:/Data/A:B;size=7; link", "/pub").unwrap();
        assert!(e.is_symlink && !type_is_unconfirmed(&e));
        assert_eq!(e.link_target.as_deref(), Some("/Data/A:B"));
        assert_eq!(e.path, "/pub/link");
        assert!(
            !parse_mlsd_entry("type=OS.unix=slinkx:/a; x", "/")
                .unwrap()
                .is_symlink
        );
    }

    /// The two outcomes are the whole point of D3(b), and they are what makes
    /// removing the caller-side filters safe. Without the distinction, every
    /// `total 12` and every `.` would be reported as an unreadable row and a
    /// recursive listing would become a wall of warnings about lines that were
    /// never entries.
    /// A listing where nothing could be read is distinguishable from an empty
    /// one, which is what lets the caller refuse to call it empty.
    ///
    /// No real server has been observed producing this: the lab servers parse
    /// cleanly, so the condition is constructed here rather than waited for.
    /// Waiting for it would be waiting for something that by construction does
    /// not arrive.
    #[test]
    fn a_listing_read_by_nobody_is_not_an_empty_listing() {
        // Rows that look like entries and cannot be read: eight fields, so the
        // Unix parser tries and fails rather than skipping them as headers.
        let unreadable = [
            "-rw-r--r-- 1 user group 123 Jan 20 10:00",
            "drwxr-xr-x 2 user group 4096 Jan 20 10:00",
        ];
        let nothing_read = read_listing(unreadable, "/srv");
        assert!(nothing_read.entries.is_empty());
        assert_eq!(
            nothing_read.unreadable, 2,
            "the rows have to be COUNTED, not just dropped: the count is the \
             only thing that tells this apart from an empty directory"
        );

        // A genuinely empty directory: the two rows `LIST -a` always adds and
        // nothing else. These are not entries and must not be counted as
        // unreadable, or every empty directory would look like a parse failure.
        let really_empty = read_listing(
            [
                "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 .",
                "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 ..",
                "total 8",
            ],
            "/srv",
        );
        assert!(really_empty.entries.is_empty());
        assert_eq!(
            really_empty.unreadable, 0,
            "an empty directory must not be mistaken for an unreadable one: \
             that would turn every empty folder into an error"
        );

        // Partial results may be displayed but cannot prove absence.
        let partial = read_listing(
            [
                "-rw-r--r--    1 user     group         123 Jan 20 10:00 real.txt",
                "-rw-r--r-- 1 user group 123 Jan 20 10:00",
            ],
            "/srv",
        );
        assert_eq!(partial.entries.len(), 1);
        assert_eq!(partial.unreadable, 1);
    }

    /// A recursive header whose path contains spaces is still a header.
    ///
    /// It was classified as an unreadable row because the only test was the
    /// absence of whitespace. Harmless while unread rows were merely logged,
    /// and harmful the moment an all-unreadable listing became an error: the
    /// header of an EMPTY directory is the only line in it, so a legitimately
    /// empty folder would have been reported as a listing we could not parse.
    ///
    /// The rows below the divider are the ones that must NOT be swept up by the
    /// widened rule, because a rule written to recognise one thing catching
    /// another that looks like it from where the rule sits is the shape this
    /// branch has already hit twice.
    #[test]
    fn a_recursive_header_with_spaces_is_not_an_unreadable_row() {
        for header in [
            "/pub/my files:",
            "/srv/data/quarterly reports 2026:",
            "/pub:",
            "subdir:",
        ] {
            let listing = read_listing([header], "/");
            assert_eq!(
                listing.unreadable, 0,
                "{header:?} is a recursive header, not a row we failed to read"
            );
            assert!(listing.entries.is_empty(), "{header:?} is not an entry");
        }

        // ---- and what the rule must still refuse to swallow ----
        // A row that really is unreadable and happens to end in a colon. It
        // has EIGHT fields, not nine: the first version of this line had nine
        // and the Unix parser read it correctly, so the assertion failed and
        // the case proved nothing about the header rule. The count is the
        // point, not the colon.
        let short = read_listing(["-rw-r--r-- 1 user group 123 Jan 20 oops:"], "/");
        assert_eq!(
            short.unreadable, 1,
            "a short row is unreadable whatever its last character"
        );
        // A perfectly good entry whose NAME ends in a colon stays an entry.
        let named = read_listing(
            ["-rw-r--r--    1 user     group         123 Jan 20 10:00 notes:"],
            "/",
        );
        assert_eq!(named.entries.len(), 1, "a file called `notes:` is a file");
        assert_eq!(named.unreadable, 0);
    }

    #[test]
    fn lines_that_were_never_entries_are_not_reported_as_unreadable() {
        let lines = [
            "total 12",
            "Total 12",
            "",
            "/pub/data:",
            "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 .",
            "drwxr-xr-x    2 user     group        4096 Jan 20 10:00 ..",
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 real.txt",
        ];
        let listing = read_listing(lines, "/");
        assert_eq!(listing.entries.len(), 1, "only one of these is an entry");
        assert_eq!(
            listing.unreadable, 0,
            "none of the others is an unreadable row: they are not rows at all"
        );
        assert!(listing.unreadable_rows.is_empty());
    }

    /// And a row that did look like one and could not be read is counted and
    /// kept, so the next server we cannot parse arrives as a report with the
    /// offending line in hand instead of a listing that is quietly short.
    ///
    /// What this can and cannot see is worth stating. The Unix parser accepts
    /// any row of nine or more whitespace-separated tokens whose first token is
    /// not a DOS date, without checking that the fields look like a mode, a
    /// link count or a size. So a line of nine words becomes an entry rather
    /// than an unreadable row, and this report never sees it. What it does see
    /// is the short rows, which is precisely the class that motivated it: a
    /// server omitting a column produces eight tokens and vanishes today.
    /// Making the Unix parser validate its fields is a behaviour change of its
    /// own and is not in this one.
    #[test]
    fn a_row_that_looked_like_one_and_failed_is_counted_and_named() {
        let lines = [
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 real.txt",
            "-rw-r--r-- 1 user group 123 Jan 20 10:00",
            "?????? nonsense",
        ];
        let listing = read_listing(lines, "/");
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(
            listing.unreadable, 2,
            "a row one column short is exactly the case this reports"
        );
        assert_eq!(
            listing.unreadable_rows.first().map(String::as_str),
            Some("-rw-r--r-- 1 user group 123 Jan 20 10:00"),
            "the report has to name a line someone can look at"
        );
    }

    /// The three parsers used to answer the same question three ways: two
    /// produced a silent `0`, and the DOS one rejected the row outright. They
    /// agree now, and the direction is deliberate.
    ///
    /// Keeping the entry is the safer half, not the lazier one. In a sync with
    /// `--delete`, a file that vanishes from the SOURCE listing makes its
    /// counterpart on the destination an orphan, and orphans are deleted. So a
    /// wrong `0` costs a bad skip, while a dropped row costs a deletion.
    #[test]
    fn an_unreadable_size_keeps_the_entry_and_says_so() {
        let cases = [
            "-rw-r--r--    1 user     group        ???? Jan 20 10:00 odd.txt",
            "01-23-24  10:30AM  ????  odd.txt",
        ];
        for line in cases {
            let entry = parse_listing(line, "/")
                .unwrap_or_else(|| panic!("the row must be kept, not dropped: {line}"));
            assert_eq!(entry.size, 0);
            assert!(
                entry.metadata.contains_key(SIZE_UNREADABLE),
                "a zero that is not a zero has to be marked: {line}"
            );
        }

        // A size that reads fine carries no marker, or the marker would mean
        // nothing.
        let good = parse_listing("01-23-24  10:30AM  12345  file.txt", "/").expect("a DOS row");
        assert_eq!(good.size, 12345);
        assert!(!good.metadata.contains_key(SIZE_UNREADABLE));
    }

    /// An MLST or MLSD line for a file with no `size` fact says nothing about
    /// its size, and the 0 it leaves is marked like an unreadable one: the
    /// CLI's `--immutable` trusted it as exact and refused every complete file
    /// on such a server as a partial. A directory needs no size.
    /// The name is what follows the one space after the facts: trimmed,
    /// ` a.txt ` was listed as `a.txt`, another file.
    #[test]
    fn an_mlsd_name_keeps_its_spaces() {
        let entry = parse_mlsd_entry("type=file;size=1;  a.txt ", "/d").expect("a file");
        assert_eq!(
            (entry.name.as_str(), entry.path.as_str()),
            (" a.txt ", "/d/ a.txt ")
        );
        let entry = parse_mlsd_entry("type=dir;   ", "/d").expect("a folder");
        assert_eq!((entry.name.as_str(), entry.path.as_str()), ("  ", "/d/  "));
    }

    /// suppaftp trims the MLST line: the entry asked as `/x/a ` comes back
    /// as `a`, and gets its name back. Any other difference is the server's.
    #[test]
    fn an_mlst_entry_takes_back_the_spaces_its_name_ended_with() {
        let mut entry = parse_mlsd_entry("type=file;size=3; /x/a", "/x").expect("a file");
        name_as_asked(&mut entry, "/x/a  ");
        assert_eq!(
            (entry.name.as_str(), entry.path.as_str()),
            ("a  ", "/x/a  ")
        );
        let mut entry = parse_mlsd_entry("type=file;size=3; /x/A.TXT", "/x").expect("a file");
        name_as_asked(&mut entry, "/x/a.txt");
        assert_eq!(
            (entry.name.as_str(), entry.path.as_str()),
            ("A.TXT", "/x/A.TXT")
        );
    }

    /// A name of spaces is lost whole from the trimmed MLST line, which then
    /// names the folder: `stat` of `/x/   ` answered with an entry `x`.
    #[test]
    fn an_mlst_entry_named_with_spaces_only_takes_back_its_name() {
        for (line, base, asked, path) in [
            ("type=file;size=3; /x/", "/x", "/x/   ", "/x/   "),
            ("type=dir; /", "/", "/  ", "/  "),
            ("type=file;size=3; /x/", "/x", "/x/ /", "/x/ "),
        ] {
            let mut entry = parse_mlsd_entry(line, base).expect("an entry");
            name_as_asked(&mut entry, asked);
            let name = path.rsplit('/').next().unwrap();
            assert_eq!((entry.name.as_str(), entry.path.as_str()), (name, path));
        }
    }

    /// A LIST row whose name is only spaces has eight fields: it was dropped,
    /// so `stat` of that file, which falls back to LIST without MLST, read it
    /// as missing. The name begins one separator after the time or the year.
    #[test]
    fn a_unix_row_named_with_spaces_only_is_listed() {
        let now = at("2026-10-31 12:00");
        for (row, name) in [
            ("-rw-r--r--    1 user  group   3 Oct 30 09:15    ", "   "),
            ("drwxr-xr-x    2 user  group 4096 Jan  5  2024  \r\n", " "),
        ] {
            let entry = parse_unix_listing(row, "/x", now).expect("an entry");
            assert_eq!(entry.name, name);
            assert_eq!(entry.path, format!("/x/{name}"));
        }
        // Eight fields and no name, or a row that is not one with a date.
        for row in [
            "-rw-r--r--    1 user  group   3 Oct 30 09:15",
            "-rw-r--r--    1 user  group   3 Oct 30 09:15 \r\n",
            "-rw-r--r--    1 user  3 Oct 30 09:15 f.txt   ",
        ] {
            assert!(parse_unix_listing(row, "/x", now).is_none(), "{row:?}");
        }
    }

    #[test]
    fn an_mlsd_file_without_a_size_fact_is_marked() {
        let file = parse_mlsd_entry("type=file;modify=20240101000000; a.txt", "/").expect("a file");
        assert_eq!(file.size, 0);
        assert!(
            file.metadata.contains_key(SIZE_UNREADABLE),
            "no size fact: {file:?}"
        );
        assert!(size_is_unreadable(&file), "what the CLI reads");
        let dir = parse_mlsd_entry("type=dir;modify=20240101000000; d", "/").expect("a dir");
        assert!(!dir.metadata.contains_key(SIZE_UNREADABLE), "{dir:?}");
        let sized =
            parse_mlsd_entry("type=file;size=3;modify=20240101000000; b.txt", "/").expect("a file");
        assert_eq!(sized.size, 3);
        assert!(!sized.metadata.contains_key(SIZE_UNREADABLE), "{sized:?}");
    }

    /// And the listing counts them, so the zeros are visible without anyone
    /// inspecting an entry.
    #[test]
    fn the_listing_counts_the_sizes_it_could_not_read() {
        let listing = read_listing(
            [
                "-rw-r--r--    1 user     group         123 Jan 20 10:00 good.txt",
                "-rw-r--r--    1 user     group        ???? Jan 20 10:00 odd.txt",
            ],
            "/",
        );
        assert_eq!(listing.entries.len(), 2, "both are kept");
        assert_eq!(listing.unreadable_sizes, 1);
        assert_eq!(listing.unreadable, 0, "neither row failed to parse");
    }

    /// A DOS row's third field is `<DIR>` or the size. Other text keeps the
    /// row in the listing, but it confirms neither a folder nor a file.
    #[test]
    fn a_dos_row_without_dir_or_numeric_size_is_listed_unconfirmed() {
        let odd = parse_listing("01-23-24  10:30AM       ????      kept.bak", "/b")
            .expect("the row stays in the listing");
        assert_eq!(odd.name, "kept.bak");
        assert!(!odd.is_dir && !odd.is_symlink);
        assert!(type_is_unconfirmed(&odd), "{odd:?}");
        assert!(size_is_unreadable(&odd), "{odd:?}");
        let file =
            parse_listing("01-23-24  10:30AM           12345 kept.bak", "/b").expect("a file");
        assert!(!type_is_unconfirmed(&file), "{file:?}");
        let dir = parse_listing("01-23-24  10:30AM       <DIR>          d", "/b").expect("a dir");
        assert!(dir.is_dir && !type_is_unconfirmed(&dir), "{dir:?}");
    }

    /// The dispatcher decides on the shape of the first token, so a DOS row
    /// long enough to reach nine tokens no longer becomes a Unix entry with the
    /// date in its permissions.
    #[test]
    fn a_long_dos_row_is_not_taken_by_the_unix_parser() {
        let entry = parse_listing("01-23-24 10:30AM 12345 a b c d e f", "/").expect("a DOS row");
        assert_eq!(entry.name, "a b c d e f");
        assert_eq!(entry.size, 12345);
        assert!(entry.permissions.is_none(), "a DOS row carries no mode");
    }

    /// The name is sliced from the line, so runs of spaces survive. A name that
    /// comes back altered addresses a path that does not exist.
    #[test]
    fn runs_of_spaces_in_a_name_survive() {
        let unix = parse_listing(
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 a  b.txt",
            "/",
        )
        .expect("a Unix row");
        assert_eq!(unix.name, "a  b.txt");

        let dos = parse_listing("01-23-24  10:30AM  12345  my  file.txt", "/").expect("a DOS row");
        assert_eq!(dos.name, "my  file.txt");
    }

    /// Only CR and LF are trimmed: a trailing space is a legal filename, and
    /// trimming it would be the same defect from the other end.
    #[test]
    fn a_trailing_space_in_a_name_is_kept_but_a_line_ending_is_not() {
        let entry = parse_listing(
            "-rw-r--r--    1 user     group         123 Jan 20 10:00 trailing \r\n",
            "/",
        )
        .expect("a Unix row");
        assert_eq!(entry.name, "trailing ");
    }

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()
    }

    fn unix_row(date: &str) -> String {
        format!("-rw-r--r--    1 user     group         123 {date} f.txt")
    }

    fn unix_date(date: &str, now: &str) -> Option<String> {
        parse_unix_listing(&unix_row(date), "/", at(now)).and_then(|e| e.modified)
    }

    #[test]
    fn a_unix_date_without_a_year_is_the_latest_one_not_in_the_future() {
        let now = "2026-09-25 12:00";
        assert_eq!(
            unix_date("Sep 24 19:41", now).as_deref(),
            Some("2026-09-24 19:41")
        );
        assert_eq!(
            unix_date("Jan 20 10:00", now).as_deref(),
            Some("2026-01-20 10:00")
        );
        // Past the day of slack: last year's.
        assert_eq!(
            unix_date("Oct 20 10:00", now).as_deref(),
            Some("2025-10-20 10:00")
        );
        // Inside the slack (a server ahead of this clock): this year.
        assert_eq!(
            unix_date("Sep 26 08:00", now).as_deref(),
            Some("2026-09-26 08:00")
        );
        // Across New Year.
        assert_eq!(
            unix_date("Dec 31 23:59", "2027-01-01 00:30").as_deref(),
            Some("2026-12-31 23:59")
        );
        // Feb 29 is read in this year or the one before, whichever has it;
        // when neither does the raw text stays.
        assert_eq!(
            unix_date("Feb 29 10:00", "2028-03-01 00:00").as_deref(),
            Some("2028-02-29 10:00")
        );
        assert_eq!(
            unix_date("Feb 29 10:00", "2029-03-01 00:00").as_deref(),
            Some("2028-02-29 10:00")
        );
        assert_eq!(
            unix_date("Feb 29 10:00", "2030-03-01 00:00").as_deref(),
            Some("Feb 29 10:00")
        );
    }

    #[test]
    fn a_unix_date_with_a_year_keeps_only_the_day() {
        let now = "2026-09-25 12:00";
        assert_eq!(
            unix_date("Sep 24  2025", now).as_deref(),
            Some("2025-09-24")
        );
        assert_eq!(unix_date("sep 24 2025", now).as_deref(), Some("2025-09-24"));
        // A date that does not read keeps its raw text, as before.
        assert_eq!(
            unix_date("set 24 2025", now).as_deref(),
            Some("set 24 2025")
        );
        assert_eq!(
            unix_date("Sep 31 2025", now).as_deref(),
            Some("Sep 31 2025")
        );
    }

    #[test]
    fn a_dos_date_reads_both_years_and_both_clocks() {
        let dos = |row: &str| parse_dos_listing(row, "/").and_then(|e| e.modified);
        assert_eq!(
            dos("09-24-26  07:41PM       12345 f.txt").as_deref(),
            Some("2026-09-24 19:41")
        );
        assert_eq!(
            dos("09-24-2026  07:41AM     12345 f.txt").as_deref(),
            Some("2026-09-24 07:41")
        );
        assert_eq!(
            dos("01-01-26  12:05AM       12345 f.txt").as_deref(),
            Some("2026-01-01 00:05")
        );
        assert_eq!(
            dos("01-01-26  12:05PM       12345 f.txt").as_deref(),
            Some("2026-01-01 12:05")
        );
        assert_eq!(
            dos("01-01-99  23:05         12345 f.txt").as_deref(),
            Some("1999-01-01 23:05")
        );
        assert_eq!(
            dos("01-01-26  13:05PM       12345 f.txt").as_deref(),
            Some("01-01-26 13:05PM")
        );
    }

    /// Some Windows servers write the year first. Their rows went to the Unix
    /// parser, and a folder listed that way was refused as unreadable.
    #[test]
    fn a_dos_listing_with_the_year_first_is_read_whole() {
        let listing = read_listing(
            [
                "2026-09-24  19:41       <DIR>          my folder",
                "2026-09-24  07:41               12345 a file with many words in it.txt",
                "2026-09-24  07:41       <DIR>          ..",
            ],
            "/pub",
        );
        assert_eq!(listing.unreadable, 0, "{:?}", listing.unreadable_rows);
        let rows: Vec<_> = listing
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.is_dir, e.size, e.modified.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("/pub/my folder", true, 0, Some("2026-09-24 19:41")),
                (
                    "/pub/a file with many words in it.txt",
                    false,
                    12345,
                    Some("2026-09-24 07:41")
                ),
            ]
        );
        for not_a_date in [
            "2026-9-24",
            "20260924",
            "2026-09-24T07",
            "2026-09-2024",
            "-rw-r--r--",
        ] {
            assert!(!is_dos_date(not_a_date), "{not_a_date}");
        }
    }

    /// A `LIST` time is the server's local time with no zone. Read as UTC and
    /// written on a downloaded file, it would be off by the server's offset and
    /// look exact, which is worse than the current time: every later comparison,
    /// ours or another tool's, would trust it. So neither a `LIST` date nor the
    /// comparison reads it as an instant.
    #[test]
    fn a_download_from_list_does_not_take_the_list_date_as_its_mtime() {
        let now = at("2026-09-25 12:00");
        let rows = [
            unix_row("Sep 24 19:41"),
            unix_row("Sep 24  2025"),
            "09-24-26  07:41PM       12345 f.txt".to_string(),
        ];
        for row in &rows {
            let entry = parse_listing_at(row, "/", now).expect("a LIST row");
            let modified = entry.modified.clone().expect("a date");
            assert_eq!(crate::parse_remote_mtime(&modified), None, "{row}");

            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("f.txt");
            std::fs::write(&file, b"x").unwrap();
            let before = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            filetime::set_file_mtime(&file, before).unwrap();
            crate::preserve_remote_mtime(file.to_str().unwrap(), entry.modified.as_deref());
            let after =
                filetime::FileTime::from_last_modification_time(&std::fs::metadata(&file).unwrap());
            assert_eq!(after, before, "{row}: the LIST date must not be written");
        }
        // The MLSD stamp is UTC by RFC 3659, and it is written.
        let mlsd = parse_mlsd_entry("type=file;size=1;modify=20260924194146; f.txt", "/")
            .and_then(|e| e.modified)
            .expect("an MLSD date");
        assert_eq!(crate::parse_remote_mtime(&mlsd), Some(1_790_278_906));
    }
    /// n1 (review of #949): a year-less Unix date is read in the year that
    /// puts it nearest to now, the next year included: on the night of 31
    /// December a server one hour ahead lists a file written on 1 January.
    #[test]
    fn a_year_less_date_just_past_new_year_reads_in_the_next_year() {
        let now = NaiveDateTime::parse_from_str("2026-12-31 23:00", "%Y-%m-%d %H:%M").unwrap();
        let entry = parse_listing_at("-rw-r--r-- 1 u g 1 Jan  1 00:30 f.txt", "/", now)
            .expect("a Unix row");
        assert_eq!(entry.modified.as_deref(), Some("2027-01-01 00:30"));
    }
}
