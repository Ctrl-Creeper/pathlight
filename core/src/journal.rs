//! Append-only JSONL journal sharing one file with Swift's `JSONLActivityEventStore`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{ActivityEvent, Confidence, CoreError, EventKind};

/// Rows written with encryption on, by any host. The protected key file sits
/// beside the journal so the app, CLI and egui shell can read the same rows.
use crate::crypt::PREFIX as ENCRYPTED_PREFIX;

#[derive(Debug, uniffi::Object)]
pub struct Journal {
    path: PathBuf,
    /// Whether rows appended from now on are encrypted. Reading does not need
    /// it: an encrypted line is recognised by its marker either way, which is
    /// what lets the setting be turned on and off without a migration.
    encrypt: bool,
    /// Keys older builds of a host sealed rows under, asked for only when a
    /// row will not open under the shared key.
    legacy_keys: Option<Arc<dyn LegacyKeys>>,
}

/// A host's older keys: the macOS app kept its key in the Keychain before
/// every host shared the key file, and those rows are still its history.
#[uniffi::export(with_foreign)]
pub trait LegacyKeys: Send + Sync + std::fmt::Debug {
    fn keys(&self) -> Vec<Vec<u8>>;
}

#[uniffi::export]
impl Journal {
    /// A journal that can also read rows sealed under a host's older keys.
    #[uniffi::constructor]
    pub fn with_legacy_keys(path: String, encrypt: bool, keys: Arc<dyn LegacyKeys>) -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::from(path),
            encrypt,
            legacy_keys: Some(keys),
        })
    }

    #[uniffi::constructor]
    pub fn new(path: String) -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::from(path),
            encrypt: false,
            legacy_keys: None,
        })
    }

    /// The same journal, appending encrypted rows.
    #[uniffi::constructor]
    pub fn encrypting(path: String) -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::from(path),
            encrypt: true,
            legacy_keys: None,
        })
    }

    /// Appends events as one line each, returning once they are on disk.
    /// Creates the directory (0700) and file (0600) as needed. An error other
    /// than [`CoreError::CommitStateUnknown`] left the journal as it was.
    pub fn append(&self, events: Vec<ActivityEvent>) -> Result<(), CoreError> {
        if events.is_empty() {
            return Ok(());
        }

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            set_permissions(parent, 0o700)?;
        }

        // The key is loaded once for the batch, and only when it is needed:
        // an unencrypted journal must never create one.
        let key = match self.encrypt {
            true => Some(crate::crypt::key_or_create(&self.path)?),
            false => None,
        };
        let mut payload = String::new();
        for event in &events {
            let line = event.to_json_line()?;
            match &key {
                Some(key) => payload.push_str(&crate::crypt::seal(key, line.as_bytes())?),
                None => payload.push_str(&line),
            }
            payload.push('\n');
        }

        // Not opened for append: Windows will not truncate through an
        // append-only handle, and both the tail repair and the rollback
        // truncate. Writers are serialised by the storage lock instead.
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.path)?;
        set_permissions(&self.path, 0o600)?;
        // Durable or not there at all: a caller advances its cursor past this
        // batch when this returns, so a batch that is half on disk has to be
        // taken back off before the error is reported.
        let start = recover_tail(&mut file)?;
        file.seek(SeekFrom::Start(start))?;
        let written = file
            .write_all(payload.as_bytes())
            .and_then(|()| file.sync_all());
        if let Err(error) = written {
            return match file.set_len(start).and_then(|()| file.sync_all()) {
                Ok(()) => Err(error.into()),
                Err(_) => Err(CoreError::CommitStateUnknown),
            };
        }
        Ok(())
    }

    /// Drops rows that are older than `retention_days`, then, if the file
    /// still would not fit in `limit_bytes`, the oldest of what is left.
    /// Returns how many rows went. Zero means unlimited, for either.
    ///
    /// A journal nothing ever trims is the one way a monitor that promises to
    /// be cheap fills a disk — the thing it exists to warn about.
    ///
    /// Age is judged per row and the cap positionally, because a row this
    /// build cannot date (an encrypted line, or a line from a newer format)
    /// must not be aged out on a guess. It still counts against the cap, and
    /// the cap drops from the front, which is oldest for an append-only file.
    /// Grouped rows are kept for `aggregate_days` instead, which is how the
    /// long tail of "this folder grew by 4 GB in March" outlives the file-level
    /// rows it was made of without keeping the whole journal that long. Older
    /// detailed rows are rolled into one row per root and UTC day before their
    /// detail expires, matching the macOS host.
    pub fn trim(
        &self,
        retention_days: u32,
        aggregate_days: u32,
        limit_bytes: u64,
    ) -> Result<u64, CoreError> {
        self.trim_at(
            retention_days,
            aggregate_days,
            limit_bytes,
            SystemTime::now(),
        )
        .map(|outcome| outcome.dropped)
    }

    /// [`Journal::append`] holding the storage lock, for a host that does not
    /// go through [`crate::store::Storage`].
    pub fn append_locked(&self, events: Vec<ActivityEvent>) -> Result<(), CoreError> {
        let _guard = self.lock()?;
        self.append(events)
    }

    /// [`Journal::trim`] holding the storage lock, against the caller's clock.
    pub fn trim_locked(
        &self,
        retention_days: u32,
        aggregate_days: u32,
        limit_bytes: u64,
        now: SystemTime,
    ) -> Result<TrimOutcome, CoreError> {
        let _guard = self.lock()?;
        self.trim_at(retention_days, aggregate_days, limit_bytes, now)
    }

    /// [`Journal::forget_root`] holding the storage lock.
    pub fn forget_root_locked(&self, root_path: String) -> Result<u64, CoreError> {
        let _guard = self.lock()?;
        self.forget_root(&root_path)
    }
}

impl Journal {
    fn lock(&self) -> std::io::Result<crate::store::StorageLock> {
        crate::store::lock_directory(self.path.parent().unwrap_or(Path::new(".")))
    }

    fn trim_at(
        &self,
        retention_days: u32,
        aggregate_days: u32,
        limit_bytes: u64,
        now: SystemTime,
    ) -> Result<TrimOutcome, CoreError> {
        let mut outcome = TrimOutcome {
            dropped: 0,
            oldest_kept: None,
        };
        if (retention_days == 0 && aggregate_days == 0 && limit_bytes == 0) || !self.path.exists() {
            return Ok(outcome);
        }
        let cutoff = |days: u32| {
            (days > 0)
                .then(|| now.checked_sub(Duration::from_secs(u64::from(days) * 86_400)))
                .flatten()
        };
        let detailed = cutoff(retention_days);
        // Grouped rows outlive the detailed rows they were made of, but
        // zero still means forever: taking the larger of the two would
        // turn "keep every group" into the detailed retention.
        let aggregate = match aggregate_days {
            0 => None,
            days => cutoff(days.max(retention_days)),
        };
        let ages = retention_days > 0 || aggregate_days > 0;
        let key = crate::crypt::key(&self.path);
        let mut legacy = None;
        // Opened only when a row has to be dated: a cap alone is positional.
        let mut verdict = |line: &str| {
            let json = ages
                .then(|| self.open_line(line, key.as_ref(), &mut legacy))
                .flatten();
            judge(json, detailed, aggregate)
        };
        let mut oldest = |timestamp: SystemTime| {
            if outcome.oldest_kept.is_none_or(|kept| timestamp < kept) {
                outcome.oldest_kept = Some(timestamp);
            }
        };

        // Two passes over the file rather than one pass holding it: this runs
        // hourly behind every watch, and the cap it enforces is a gigabyte by
        // default. The only thing resident is the rollup table, bounded by the
        // watched roots times the days between the two windows.
        let mut rollups: HashMap<(String, u64), ActivityEvent> = HashMap::new();
        let mut total = 0u64;
        let mut kept = 0u64;
        let mut kept_bytes = 0u64;
        for line in self.lines()? {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            total += 1;
            match verdict(&line) {
                Verdict::Keep(timestamp) => {
                    kept += 1;
                    kept_bytes += line.len() as u64 + 1;
                    timestamp.into_iter().for_each(&mut oldest);
                }
                Verdict::Roll(event) => roll_up(&mut rollups, &event),
                Verdict::Drop => {}
            }
        }

        let mut grouped: Vec<((String, u64), ActivityEvent)> = rollups.into_iter().collect();
        grouped.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
        grouped
            .iter()
            .for_each(|(_, event)| oldest(event.timestamp));
        let rolled = grouped
            .iter()
            .map(|(_, event)| self.encoded_line(event))
            .collect::<Result<Vec<String>, CoreError>>()?;
        kept_bytes += rolled.iter().map(|line| line.len() as u64 + 1).sum::<u64>();

        // What the cap has to take off the front, front being oldest for an
        // append-only file.
        let mut over = match limit_bytes {
            0 => 0,
            limit => kept_bytes.saturating_sub(limit),
        };
        if kept == total && rolled.is_empty() && over == 0 {
            return Ok(outcome);
        }

        // Written beside the journal and renamed over it, so a crash halfway
        // through leaves the old journal rather than half a new one.
        let temporary = self.path.with_extension("jsonl.trimming");
        let mut file = std::io::BufWriter::new(fs::File::create(&temporary)?);
        set_permissions(&temporary, 0o600)?;
        let mut written = 0u64;
        let mut emit = |line: &str| -> Result<(), CoreError> {
            if over > 0 {
                over = over.saturating_sub(line.len() as u64 + 1);
                return Ok(());
            }
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
            written += 1;
            Ok(())
        };
        for line in self.lines()? {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            if matches!(verdict(&line), Verdict::Keep(_)) {
                emit(&line)?;
            }
        }
        // Grouped rows last, so a cap tight enough to bite spends the detailed
        // rows it can rebuild them from before spending the groups themselves.
        for line in &rolled {
            emit(line)?;
        }

        let file = file.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &self.path)?;
        outcome.dropped = total.saturating_sub(written);
        Ok(outcome)
    }
}

#[uniffi::export]
impl Journal {
    /// Newest first, then path descending, limited — the same order Swift returns.
    pub fn load(&self, root_path: String, limit: u32) -> Result<Vec<ActivityEvent>, CoreError> {
        if limit == 0 || !self.path.exists() {
            return Ok(Vec::new());
        }

        let root = crate::paths::normalize(&root_path);
        let key = crate::crypt::key(&self.path);
        let mut legacy = None;
        let mut events = Vec::new();
        for line in self.lines()? {
            let Some(line) = text(line)? else { continue };
            let event = self
                .open_line(&line, key.as_ref(), &mut legacy)
                .and_then(|json| ActivityEvent::from_json_line(&json).ok());
            if let Some(event) = event {
                if crate::paths::normalize(&event.root_path) == root {
                    events.push(event);
                }
            }
        }

        events.sort_by(|lhs, rhs| {
            rhs.timestamp
                .cmp(&lhs.timestamp)
                .then_with(|| rhs.path.cmp(&lhs.path))
        });
        events.truncate(limit as usize);
        Ok(events)
    }

    /// Dashboard history for one root: buckets, totals, and the page of rows
    /// `query` asked for.
    pub fn load_history(
        &self,
        root_path: String,
        limit: u32,
        bucket_interval_secs: u64,
        query: crate::history::Query,
    ) -> Result<crate::HistorySnapshot, CoreError> {
        // Streamed, not loaded: the totals have to cover every retained row,
        // but only the page has to be held, and the journal is capped in
        // gigabytes while the page is a screenful.
        //
        // And resumed, not repeated: a dashboard asks the same question after
        // every flush, and the answer to it only ever gains the rows appended
        // since. Reading the whole file each time cost seconds per refresh on
        // a journal of a few hundred megabytes.
        let root = crate::paths::normalize(&root_path);
        let asked = (self.path.clone(), root.clone(), limit, bucket_interval_secs);
        let mut file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(crate::history::Builder::new(
                    &root_path,
                    bucket_interval_secs,
                    limit,
                    &query,
                    SystemTime::now(),
                )
                .finish());
            }
            Err(error) => return Err(error.into()),
        };
        let resumed = take_resume(&asked, &query).filter(|resume| resume.still_holds(&mut file));
        let mut resume = resumed.unwrap_or_else(|| Resume {
            asked,
            query: query.clone(),
            offset: 0,
            head: Vec::new(),
            tail: Vec::new(),
            history: crate::history::Builder::new(
                &root_path,
                bucket_interval_secs,
                limit,
                &query,
                SystemTime::now(),
            ),
        });

        file.seek(SeekFrom::Start(resume.offset))?;
        let mut reader = std::io::BufReader::new(file);
        let key = crate::crypt::key(&self.path);
        let mut legacy = None;
        // A sealed row that will not open may open once its key is back (a
        // locked Keychain), so a read that met one is not remembered.
        let mut unopened = false;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            // A line without its newline is a row still being written.
            if read == 0 || line.last() != Some(&b'\n') {
                break;
            }
            resume.offset += read as u64;
            let Ok(text) = std::str::from_utf8(&line[..read - 1]) else {
                continue;
            };
            let Some(json) = self.open_line(text, key.as_ref(), &mut legacy) else {
                unopened |= text.starts_with(ENCRYPTED_PREFIX);
                continue;
            };
            let Ok(event) = ActivityEvent::from_json_line(&json) else {
                continue;
            };
            if crate::paths::normalize(&event.root_path) == root {
                resume.history.push(event);
            }
        }

        let snapshot = resume.history.snapshot(SystemTime::now());
        let mut file = reader.into_inner();
        if !unopened && resume.mark(&mut file).is_ok() {
            keep_resume(resume);
        }
        Ok(snapshot)
    }
}

/// How many bytes at each end of what was read are compared before a read is
/// resumed.
const RESUME_MARK: u64 = 256;

/// How many questions are remembered: a few watched folders and the search
/// somebody is in the middle of.
const RESUMES_KEPT: usize = 8;

/// A history read that can be carried on from where it stopped.
struct Resume {
    /// Journal, root, page size and bucket width.
    asked: (PathBuf, String, u32, u64),
    query: crate::history::Query,
    /// How far into the journal `history` has been fed.
    offset: u64,
    /// The first and last bytes of what was read. Trim, forget and a rolled
    /// back append all rewrite the file, and every one of them moves or
    /// changes these.
    head: Vec<u8>,
    tail: Vec<u8>,
    history: crate::history::Builder,
}

impl Resume {
    fn marks(&self, file: &mut fs::File) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
        let length = self.offset.min(RESUME_MARK);
        let mut head = vec![0; length as usize];
        let mut tail = vec![0; length as usize];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut head)?;
        file.seek(SeekFrom::Start(self.offset - length))?;
        file.read_exact(&mut tail)?;
        Ok((head, tail))
    }

    fn mark(&mut self, file: &mut fs::File) -> std::io::Result<()> {
        (self.head, self.tail) = self.marks(file)?;
        Ok(())
    }

    /// Whether the file still starts with exactly what this read consumed.
    fn still_holds(&self, file: &mut fs::File) -> bool {
        self.marks(file)
            .is_ok_and(|(head, tail)| head == self.head && tail == self.tail)
    }
}

static RESUMES: std::sync::Mutex<Vec<Resume>> = std::sync::Mutex::new(Vec::new());

/// Taken out rather than borrowed, so the lock is never held across a read:
/// two reads of one question at once just means one of them starts over.
fn take_resume(
    asked: &(PathBuf, String, u32, u64),
    query: &crate::history::Query,
) -> Option<Resume> {
    let mut resumes = RESUMES.lock().ok()?;
    let found = resumes
        .iter()
        .position(|resume| &resume.asked == asked && &resume.query == query)?;
    Some(resumes.remove(found))
}

fn keep_resume(resume: Resume) {
    let Ok(mut resumes) = RESUMES.lock() else {
        return;
    };
    if resumes.len() >= RESUMES_KEPT {
        resumes.remove(0);
    }
    resumes.push(resume);
}

impl Journal {
    /// [`readable`], falling back to the host's older keys. `legacy` is the
    /// caller's cache for one read: the host is asked at most once, and not at
    /// all while every row opens under the shared key.
    fn open_line(
        &self,
        line: &str,
        key: Option<&[u8; 32]>,
        legacy: &mut Option<Vec<[u8; 32]>>,
    ) -> Option<String> {
        if let Some(text) = readable(line, key) {
            return Some(text);
        }
        let source = self.legacy_keys.as_ref()?;
        legacy
            .get_or_insert_with(|| {
                source
                    .keys()
                    .into_iter()
                    .filter_map(|key| key.try_into().ok())
                    .collect()
            })
            .iter()
            .find_map(|key| readable(line, Some(key)))
    }

    /// The journal a line at a time. Trim is the caller that needs it: it has
    /// to survive a journal as large as the cap it is there to enforce.
    fn lines(&self) -> Result<std::io::Lines<std::io::BufReader<fs::File>>, CoreError> {
        Ok(std::io::BufReader::new(fs::File::open(&self.path)?).lines())
    }

    /// Deletes every row recorded for `root_path`, grouped rows included.
    /// Returns how many went. A row this build cannot read stays: it may be
    /// any folder's, and deleting it on a guess could take another's history.
    pub fn forget_root(&self, root_path: &str) -> Result<u64, CoreError> {
        if !self.path.exists() {
            return Ok(0);
        }
        let root = crate::paths::normalize(root_path);
        let key = crate::crypt::key(&self.path);
        // Written beside the journal and renamed over it, like trim.
        let temporary = self.path.with_extension("jsonl.forgetting");
        let mut file = std::io::BufWriter::new(fs::File::create(&temporary)?);
        set_permissions(&temporary, 0o600)?;
        let mut dropped = 0u64;
        let mut legacy = None;
        for line in self.lines()? {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            let theirs = self
                .open_line(&line, key.as_ref(), &mut legacy)
                .and_then(|json| ActivityEvent::from_json_line(&json).ok())
                .is_some_and(|event| crate::paths::normalize(&event.root_path) == root);
            if theirs {
                dropped += 1;
                continue;
            }
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
        }
        let file = file.into_inner().map_err(|error| error.into_error())?;
        if dropped == 0 {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return Ok(0);
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &self.path)?;
        Ok(dropped)
    }

    fn encoded_line(&self, event: &ActivityEvent) -> Result<String, CoreError> {
        let line = event.to_json_line()?;
        if !self.encrypt {
            return Ok(line);
        }
        let key = crate::crypt::key_or_create(&self.path)?;
        crate::crypt::seal(&key, line.as_bytes())
    }
}

/// What a trim left behind.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TrimOutcome {
    /// How many rows went.
    pub dropped: u64,
    /// The oldest row it could date and kept, grouped rows included. A host
    /// that trims often can tell from this that nothing is due yet without
    /// reading the journal again. `None` when no row was dated.
    pub oldest_kept: Option<SystemTime>,
}

/// Where the last complete row ends, after cutting off an unterminated tail
/// a crashed append left. That batch was never acknowledged, so whoever wrote
/// it replays it.
fn recover_tail(file: &mut fs::File) -> std::io::Result<u64> {
    let end = file.seek(SeekFrom::End(0))?;
    if end == 0 {
        return Ok(0);
    }
    let mut block = vec![0u8; 64 * 1024];
    let mut search_end = end;
    while search_end > 0 {
        let start = search_end.saturating_sub(block.len() as u64);
        let chunk = &mut block[..(search_end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        if let Some(newline) = chunk.iter().rposition(|byte| *byte == b'\n') {
            let complete = start + newline as u64 + 1;
            if complete < end {
                file.set_len(complete)?;
                file.sync_all()?;
            }
            return Ok(complete);
        }
        search_end = start;
    }
    file.set_len(0)?;
    file.sync_all()?;
    Ok(0)
}

/// One line for a reader. Bytes that are not text are a damaged row, not a
/// damaged journal: the rows around them are still somebody's history.
fn text(line: std::io::Result<String>) -> Result<Option<String>, CoreError> {
    match line {
        Ok(line) => Ok(Some(line)),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// What the retention windows say about one line. Trim asks twice — once to
/// size the result, once to write it — so the rule lives in one place.
enum Verdict {
    /// Too new to age out, or a row this build cannot read. The row's time
    /// when it could be read.
    Keep(Option<SystemTime>),
    /// Past its detail but still inside the grouped window.
    Roll(ActivityEvent),
    /// Past every window.
    Drop,
}

fn judge(
    json: Option<String>,
    detailed: Option<SystemTime>,
    aggregate: Option<SystemTime>,
) -> Verdict {
    let Some(event) = json.and_then(|json| ActivityEvent::from_json_line(&json).ok()) else {
        // A row this build cannot read, or one nothing asked to date, is not
        // aged out on a guess.
        return Verdict::Keep(None);
    };
    let inside_groups = aggregate.is_none_or(|cutoff| event.timestamp >= cutoff);
    if event.kind == EventKind::Aggregate {
        return match inside_groups {
            true => Verdict::Keep(Some(event.timestamp)),
            false => Verdict::Drop,
        };
    }
    if detailed.is_none_or(|cutoff| event.timestamp >= cutoff) {
        return Verdict::Keep(Some(event.timestamp));
    }
    match inside_groups {
        true => Verdict::Roll(event),
        false => Verdict::Drop,
    }
}

/// Folds one expired detailed row into its root-and-UTC-day group.
fn roll_up(rollups: &mut HashMap<(String, u64), ActivityEvent>, event: &ActivityEvent) {
    let day_seconds = event
        .timestamp
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
        * 86_400;
    let group = rollups
        .entry((event.root_path.clone(), day_seconds))
        .or_insert_with(|| ActivityEvent {
            kind: EventKind::Aggregate,
            path: event.root_path.clone(),
            root_path: event.root_path.clone(),
            timestamp: UNIX_EPOCH + Duration::from_secs(day_seconds),
            byte_delta: Some(0),
            confidence: Confidence::Confirmed,
            previous_path: None,
            affected_item_count: 0,
            process_name: None,
        });
    group.affected_item_count = group
        .affected_item_count
        .saturating_add(event.affected_item_count);
    group.byte_delta = match (group.byte_delta, event.byte_delta) {
        (Some(total), Some(delta)) => Some(total.saturating_add(delta)),
        _ => None,
    };
    group.confidence = if group.byte_delta.is_none() {
        Confidence::Unknown
    } else if group.confidence == Confidence::Confirmed && event.confidence == Confidence::Confirmed
    {
        Confidence::Confirmed
    } else {
        Confidence::Estimated
    };
}

/// The json behind a line, decrypting when the line is encrypted and this
/// machine has the key. `None` for a row this build cannot read.
pub(crate) fn readable(line: &str, key: Option<&[u8; 32]>) -> Option<String> {
    if !line.starts_with(ENCRYPTED_PREFIX) {
        return Some(line.to_owned());
    }
    String::from_utf8(crate::crypt::open(key?, line)?).ok()
}

#[cfg(unix)]
pub(crate) fn set_permissions(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(crate) fn set_permissions(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}
