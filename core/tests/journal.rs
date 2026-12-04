//! What the journal keeps and what it lets go.

use std::fs;
use std::time::{Duration, SystemTime};

use pathlight_core::{ActivityEvent, Confidence, EventKind, Journal};

const ROOT: &str = "/Users/example/Downloads";

fn event(name: &str, days_ago: u64) -> ActivityEvent {
    ActivityEvent {
        kind: EventKind::Modified,
        path: format!("{ROOT}/{name}"),
        root_path: ROOT.into(),
        timestamp: SystemTime::now() - Duration::from_secs(days_ago * 86_400),
        byte_delta: Some(1_024),
        confidence: Confidence::Confirmed,
        previous_path: None,
        affected_item_count: 1,
        process_name: None,
    }
}

fn at(dir: &std::path::Path) -> std::sync::Arc<Journal> {
    Journal::new(
        dir.join("activity-events.jsonl")
            .to_string_lossy()
            .into_owned(),
    )
}

fn lines(dir: &std::path::Path) -> Vec<String> {
    fs::read_to_string(dir.join("activity-events.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn rows_past_the_retention_window_are_dropped_and_the_rest_stay_readable() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal
        .append(vec![event("old.bin", 400), event("recent.bin", 3)])
        .unwrap();

    assert_eq!(journal.trim(180, 180, 0).unwrap(), 1);

    let kept = journal.load(ROOT.to_owned(), 100).unwrap();
    assert_eq!(kept.len(), 1, "kept: {kept:#?}");
    assert!(kept[0].path.ends_with("recent.bin"));
    // Trimming rewrites the file, so the survivor has to still parse as a row
    // rather than as a line that merely looks like one.
    assert_eq!(lines(dir.path()).len(), 1);
}

#[test]
fn a_cap_drops_the_oldest_until_the_file_fits() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal
        .append(
            (0..10)
                .map(|n| event(&format!("f{n}.bin"), 10 - n))
                .collect(),
        )
        .unwrap();
    let one_row = lines(dir.path())[0].len() as u64 + 1;

    let dropped = journal.trim(0, 0, one_row * 3).unwrap();

    assert_eq!(dropped, 7);
    let kept = journal.load(ROOT.to_owned(), 100).unwrap();
    assert_eq!(kept.len(), 3);
    // The newest three, because the oldest are the ones that go.
    assert!(kept.iter().any(|row| row.path.ends_with("f9.bin")));
    assert!(!kept.iter().any(|row| row.path.ends_with("f0.bin")));
}

/// A row this build cannot date must not be aged out on a guess — for example,
/// when a copied journal does not include its key file.
#[test]
fn a_row_this_build_cannot_read_is_not_aged_out() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal.append(vec![event("old.bin", 400)]).unwrap();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("activity-events.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut file, b"pathlight:v1:aes-gcm:ciphertext\n").unwrap();
    drop(file);

    assert_eq!(journal.trim(180, 180, 0).unwrap(), 1);

    assert_eq!(lines(dir.path()), ["pathlight:v1:aes-gcm:ciphertext"]);
}

#[test]
fn nothing_to_drop_leaves_the_file_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal.append(vec![event("recent.bin", 1)]).unwrap();
    let before = fs::metadata(dir.path().join("activity-events.jsonl"))
        .unwrap()
        .modified()
        .unwrap();

    assert_eq!(journal.trim(180, 180, 1 << 30).unwrap(), 0);

    assert_eq!(
        fs::metadata(dir.path().join("activity-events.jsonl"))
            .unwrap()
            .modified()
            .unwrap(),
        before,
        "an unnecessary rewrite is a write the watch on this folder would record"
    );
    // A journal with no file yet is the first-run state, not an error.
    let empty = tempfile::tempdir().unwrap();
    let unwritten = at(empty.path());
    assert_eq!(unwritten.trim(180, 180, 1 << 30).unwrap(), 0);
}

/// The whole point of the setting: what lands on disk is not readable by
/// looking at it, and Pathlight itself still reads it back whole.
#[test]
fn encrypted_rows_are_unreadable_on_disk_and_readable_through_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("activity-events.jsonl")
        .to_string_lossy()
        .into_owned();
    let journal = Journal::encrypting(path.clone());
    journal.append(vec![event("secret.bin", 1)]).unwrap();

    let written = lines(dir.path());
    assert_eq!(written.len(), 1);
    assert!(
        written[0].starts_with("pathlight:v1:aes-gcm:"),
        "{written:?}"
    );
    assert!(!written[0].contains("secret.bin"), "{written:?}");

    // Read back by a journal that was never told about encryption: the marker
    // on the line is what says how to read it, so turning the setting off
    // does not hide what was already recorded.
    let events = Journal::new(path).load(ROOT.to_owned(), 10).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].path, format!("{ROOT}/secret.bin"));

    // And retention still applies to a row it can read, which is what would
    // silently stop working if encrypted rows were only ever skipped.
    assert_eq!(journal.trim(180, 180, 0).unwrap(), 0);
    journal.append(vec![event("old.bin", 400)]).unwrap();
    assert_eq!(journal.trim(180, 180, 0).unwrap(), 1);
}

/// Without the key the rows stay on disk and stay unread. A journal copied
/// off this machine is the case the setting exists for.
#[test]
fn a_journal_without_its_key_reads_nothing_and_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("activity-events.jsonl")
        .to_string_lossy()
        .into_owned();
    Journal::encrypting(path.clone())
        .append(vec![event("secret.bin", 400)])
        .unwrap();
    fs::remove_file(dir.path().join("activity-events.key")).unwrap();

    let journal = Journal::new(path);
    assert!(journal.load(ROOT.to_owned(), 10).unwrap().is_empty());
    assert_eq!(
        journal.trim(180, 180, 0).unwrap(),
        0,
        "a row it cannot date was aged out on a guess"
    );
}

/// The long tail: a grouped row says how much a folder changed and outlives
/// the file-level rows it was made of, so a year-old total survives a
/// retention that the list of files does not.
#[test]
fn a_grouped_row_outlives_the_file_rows_it_was_made_of() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    let mut grouped = event("", 400);
    grouped.kind = EventKind::Aggregate;
    grouped.path = format!("{ROOT}/");
    journal
        .append(vec![event("old.bin", 400), grouped, event("recent.bin", 3)])
        .unwrap();

    assert_eq!(journal.trim(180, 730, 0).unwrap(), 0);
    let kept = journal.load(ROOT.to_owned(), 100).unwrap();
    assert_eq!(kept.len(), 3, "kept: {kept:#?}");
    assert_eq!(
        kept.iter()
            .filter(|row| row.kind == EventKind::Aggregate)
            .count(),
        2,
        "the existing grouped row and the daily rollup both survive"
    );
    assert!(kept.iter().any(|row| row.path.ends_with("recent.bin")));

    // And a grouped row past its own retention goes like anything else: this
    // is a longer window, not an exemption.
    assert_eq!(journal.trim(180, 365, 0).unwrap(), 2);
    assert_eq!(journal.load(ROOT.to_owned(), 100).unwrap().len(), 1);
}

#[test]
fn old_file_rows_roll_up_by_root_and_utc_day_before_detail_expires() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    let day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_006_400);
    let mut first = event("first.bin", 0);
    first.timestamp = day + Duration::from_secs(60);
    first.byte_delta = Some(4_096);
    first.affected_item_count = 2;
    let mut second = event("second.bin", 0);
    second.timestamp = day + Duration::from_secs(3_600);
    second.byte_delta = None;
    second.confidence = Confidence::Estimated;
    second.affected_item_count = 3;
    journal.append(vec![first, second]).unwrap();

    // Both rows are older than the detailed cutoff relative to this process's
    // current date, but young enough for a deliberately broad aggregate tail.
    journal.trim(1, 100_000, 0).unwrap();

    let kept = journal.load(ROOT.to_owned(), 100).unwrap();
    assert_eq!(kept.len(), 1, "kept: {kept:#?}");
    let rollup = &kept[0];
    assert_eq!(rollup.kind, EventKind::Aggregate);
    assert_eq!(rollup.path, ROOT);
    assert_eq!(rollup.timestamp, day);
    assert_eq!(
        rollup.byte_delta, None,
        "an unknown input cannot become zero"
    );
    assert_eq!(rollup.confidence, Confidence::Unknown);
    assert_eq!(rollup.affected_item_count, 5);
}

/// Zero days is forever for grouped rows too. Taking the larger of the two
/// windows would read "keep every total" as the detailed retention and drop
/// the very rows the setting asks to keep.
#[test]
fn zero_aggregate_days_keeps_grouped_rows_forever() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    let mut grouped = event("", 4_000);
    grouped.kind = EventKind::Aggregate;
    grouped.path = format!("{ROOT}/");
    journal
        .append(vec![grouped, event("recent.bin", 3)])
        .unwrap();

    assert_eq!(journal.trim(180, 0, 0).unwrap(), 0);
    assert_eq!(journal.load(ROOT.to_owned(), 100).unwrap().len(), 2);
}

/// The cap and the rollup meet in one trim: the group is written after the
/// rows it replaced, so the cap spends the detail it can still be rebuilt
/// from before it spends the summary. The file has to end up inside the cap
/// either way, which is what the two passes have to agree about.
#[test]
fn a_cap_that_bites_after_a_rollup_still_fits_and_keeps_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal
        .append(
            (0..10)
                .map(|n| event(&format!("old{n}.bin"), 400))
                .chain((0..5).map(|n| event(&format!("new{n}.bin"), 5 - n)))
                .collect(),
        )
        .unwrap();
    let cap = (lines(dir.path())[0].len() as u64 + 1) * 3;

    journal.trim(180, 3_650, cap).unwrap();

    let size = fs::metadata(dir.path().join("activity-events.jsonl"))
        .unwrap()
        .len();
    assert!(size <= cap, "{size} bytes left over a {cap} byte cap");
    let kept = journal.load(ROOT.to_owned(), 100).unwrap();
    assert_eq!(
        kept.iter()
            .filter(|row| row.kind == EventKind::Aggregate)
            .count(),
        1,
        "the grouped row went before the detail it summarised: {kept:?}"
    );
    assert!(kept.iter().any(|row| row.path.ends_with("new4.bin")));
}

#[derive(Debug)]
struct OldKey([u8; 32]);

impl pathlight_core::LegacyKeys for OldKey {
    fn keys(&self) -> Vec<Vec<u8>> {
        vec![self.0.to_vec()]
    }
}

/// Rows a host sealed before the shared key file existed are still that
/// person's history: the journal reads them once the host hands its old key
/// over, in the list and in the dashboard totals alike.
#[test]
fn rows_sealed_under_a_hosts_older_key_are_read_through_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity-events.jsonl");
    let old = [7u8; 32];
    let row = event("old.bin", 1).to_json_line().unwrap();
    let sealed = pathlight_core::crypt::seal_storage_line(row.into_bytes(), old.to_vec()).unwrap();
    fs::write(&path, format!("{sealed}\n")).unwrap();
    let path = path.to_string_lossy().into_owned();

    assert!(Journal::new(path.clone())
        .load(ROOT.to_owned(), 10)
        .unwrap()
        .is_empty());

    let journal = Journal::with_legacy_keys(path, false, std::sync::Arc::new(OldKey(old)));
    assert_eq!(journal.load(ROOT.to_owned(), 10).unwrap().len(), 1);
    let history = journal
        .load_history(ROOT.to_owned(), 10, 3_600, Default::default())
        .unwrap();
    assert_eq!(history.event_count, 1);
}

/// A damaged row costs that row. It must not cost the history around it.
#[test]
fn bytes_that_are_not_text_cost_one_row_and_not_the_journal() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal.append(vec![event("before.bin", 2)]).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("activity-events.jsonl"))
        .unwrap()
        .write_all(b"\xff\xfe not text\n")
        .unwrap();
    journal.append(vec![event("after.bin", 1)]).unwrap();

    assert_eq!(journal.load(ROOT.to_owned(), 10).unwrap().len(), 2);
    let history = journal
        .load_history(ROOT.to_owned(), 10, 3_600, Default::default())
        .unwrap();
    assert_eq!(history.event_count, 2);
}

/// A crash mid-append leaves half a row and no newline. The batch was never
/// acknowledged, so the next append cuts it off rather than gluing a good row
/// onto the end of a bad one.
#[test]
fn an_unterminated_tail_is_cut_off_before_the_next_append() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal.append(vec![event("before-crash.bin", 2)]).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("activity-events.jsonl"))
        .unwrap()
        .write_all(b"{\"torn\":")
        .unwrap();

    journal
        .append_locked(vec![event("after-restart.bin", 1)])
        .unwrap();

    let rows = lines(dir.path());
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| !row.contains("torn")));
    assert_eq!(journal.load(ROOT.to_owned(), 10).unwrap().len(), 2);
}

/// Rows under a host's older key are dated like any other, so they age out
/// instead of being kept forever as rows nobody can read; and the outcome
/// names the oldest row left, against the clock the caller gave.
#[test]
fn trim_dates_rows_under_an_older_key_and_reports_the_oldest_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity-events.jsonl");
    let old = [7u8; 32];
    let seal = |event: ActivityEvent| {
        let row = event.to_json_line().unwrap().into_bytes();
        pathlight_core::crypt::seal_storage_line(row, old.to_vec()).unwrap()
    };
    let recent = event("recent.bin", 3);
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            seal(event("ancient.bin", 400)),
            seal(recent.clone())
        ),
    )
    .unwrap();
    let journal = Journal::with_legacy_keys(
        path.to_string_lossy().into_owned(),
        false,
        std::sync::Arc::new(OldKey(old)),
    );

    let outcome = journal.trim_locked(30, 30, 0, SystemTime::now()).unwrap();

    assert_eq!(outcome.dropped, 1);
    let kept = journal.load(ROOT.to_owned(), 10).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(outcome.oldest_kept, Some(kept[0].timestamp));
}

/// A second read is carried on from the first, so it must give the answer a
/// first read would have: after an append, and after a rewrite took rows away.
#[test]
fn a_repeated_history_read_matches_a_fresh_one_after_appends_and_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    let read = || {
        journal
            .load_history(ROOT.to_owned(), 10, 3_600, Default::default())
            .unwrap()
    };

    journal
        .append(vec![event("old.bin", 400), event("a.bin", 3)])
        .unwrap();
    assert_eq!(read().event_count, 2);

    journal.append(vec![event("b.bin", 2)]).unwrap();
    let grown = read();
    assert_eq!(grown.event_count, 3);
    assert_eq!(grown.total_net_byte_delta, 3 * 1_024);
    assert!(grown.recent_events[0].path.ends_with("b.bin"));

    // Half a row with no newline is still being written: not counted, and
    // counted once when the rest of it lands.
    let row = event("c.bin", 1).to_json_line().unwrap();
    let (first, rest) = row.split_at(row.len() / 2);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("activity-events.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut file, first.as_bytes()).unwrap();
    assert_eq!(read().event_count, 3);
    std::io::Write::write_all(&mut file, format!("{rest}\n").as_bytes()).unwrap();
    assert_eq!(read().event_count, 4);

    assert_eq!(journal.trim(180, 180, 0).unwrap(), 1);
    let trimmed = read();
    assert_eq!(trimmed.event_count, 3);
    assert_eq!(trimmed.total_net_byte_delta, 3 * 1_024);

    journal.forget_root(ROOT).unwrap();
    assert_eq!(read().event_count, 0);
}

#[cfg(unix)]
#[test]
fn load_history_returns_error_when_journal_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let journal = at(dir.path());
    journal.append(vec![event("a.bin", 1)]).unwrap();

    let path = dir.path().join("activity-events.jsonl");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let result = journal.load_history(ROOT.to_owned(), 10, 3_600, Default::default());
    // Restore permissions before assertions so tempdir cleanup always succeeds.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    assert!(
        result.is_err(),
        "expected error when journal file is unreadable"
    );
}
