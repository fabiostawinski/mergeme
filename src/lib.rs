use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeZone};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "avi", "mkv"];
pub const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "webp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Photo,
}

fn has_extension(path: &Path, exts: &[&str]) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// The kind of media `path` is, based on its extension, or `None` if it's
/// neither a recognized video nor image extension.
pub fn media_kind(path: &Path) -> Option<MediaKind> {
    if has_extension(path, VIDEO_EXTENSIONS) {
        Some(MediaKind::Video)
    } else if has_extension(path, IMAGE_EXTENSIONS) {
        Some(MediaKind::Photo)
    } else {
        None
    }
}

/// Recursively finds video and picture files under `dir`, skipping macOS
/// junk files and Takeout sidecar JSON/HTML files.
pub fn scan_media(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    collect(dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// Whether `path` is a playable video ffprobe can read a duration from.
/// Catches truncated/corrupt files (e.g. a recording cut short mid-write,
/// leaving an MP4 with no moov atom) before they abort a batch encode.
pub fn is_readable_video(path: &Path) -> bool {
    Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .arg(path)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Whether `path` is a picture ffprobe can decode a video frame from.
/// Catches truncated/corrupt images before they abort a batch encode.
pub fn is_readable_image(path: &Path) -> bool {
    Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width"])
        .arg(path)
        .output()
        .map(|out| out.status.success() && !out.stdout.is_empty())
        .unwrap_or(false)
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            collect(&p, out)?;
        } else if p.is_file() && !name.starts_with("._") && name != ".DS_Store" && media_kind(&p).is_some() {
            out.push(p);
        }
    }
    Ok(())
}

fn extract_json_number(body: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\"");
    let i = body.find(&pat)? + pat.len();
    let rest = &body[i..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let digits: String = after_colon.chars().skip_while(|c| *c == '"').take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Like `extract_json_number`, but scoped to the first `outer_key` object in
/// `body` — Takeout's sidecar JSON has multiple `timestamp` fields
/// (`creationTime`, `photoTakenTime`, ...), so searching for the key name
/// alone finds whichever one happens to come first in the file, not
/// necessarily the one intended.
fn extract_nested_json_number(body: &str, outer_key: &str, inner_key: &str) -> Option<u64> {
    let outer_pos = body.find(&format!("\"{outer_key}\""))?;
    extract_json_number(&body[outer_pos..], inner_key)
}

/// Google Takeout writes a sidecar JSON per media file with the true capture
/// time in `photoTakenTime.timestamp` (epoch seconds) — more reliable than
/// embedded EXIF, which Takeout sometimes strips or rewrites. Not
/// `creationTime.timestamp`, which is when the file was uploaded/backed up
/// to Google Photos and can be much later than capture (e.g. a bulk backup).
fn takeout_sidecar_time(path: &Path) -> Option<u64> {
    let fname = path.file_name()?.to_str()?;
    let dir = path.parent()?;
    for candidate in [format!("{fname}.json"), format!("{fname}.supplemental-metadata.json")] {
        let sidecar = dir.join(&candidate);
        if let Ok(body) = fs::read_to_string(&sidecar) {
            if let Some(secs) = extract_nested_json_number(&body, "photoTakenTime", "timestamp") {
                return Some(secs);
            }
        }
    }
    None
}

/// When a file was captured, as far as its metadata says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTime {
    /// A known moment, plus the UTC offset the camera was set to, when the
    /// metadata records one.
    Instant { utc_secs: i64, zone: Option<FixedOffset> },
    /// A wall-clock reading with no zone (EXIF `DateTimeOriginal` without
    /// `OffsetTimeOriginal`), so the moment depends on where it was taken.
    WallClock(NaiveDateTime),
}

impl CaptureTime {
    fn zone(&self) -> Option<FixedOffset> {
        match self {
            CaptureTime::Instant { zone, .. } => *zone,
            CaptureTime::WallClock(_) => None,
        }
    }

    /// The capture moment in the camera's own zone, or in `fallback` when the
    /// metadata has none (`None` meaning this computer's zone).
    pub fn resolve(&self, fallback: Option<FixedOffset>) -> Option<DateTime<FixedOffset>> {
        match (*self, self.zone().or(fallback)) {
            (CaptureTime::Instant { utc_secs, .. }, Some(zone)) => zone.timestamp_opt(utc_secs, 0).single(),
            (CaptureTime::Instant { utc_secs, .. }, None) => {
                Local.timestamp_opt(utc_secs, 0).single().map(|t| t.fixed_offset())
            }
            (CaptureTime::WallClock(naive), Some(zone)) => zone.from_local_datetime(&naive).single(),
            (CaptureTime::WallClock(naive), None) => {
                Local.from_local_datetime(&naive).earliest().map(|t| t.fixed_offset())
            }
        }
    }
}

/// Parses an exiftool date such as `2026:12:10 20:11:57`, optionally followed
/// by subseconds and a zone (`-03:00`, `+0100`, `Z`). Rejects the all-zero
/// placeholder some cameras write when their clock was never set.
fn parse_exif_datetime(raw: &str) -> Option<(NaiveDateTime, Option<FixedOffset>)> {
    let raw = raw.trim();
    let naive = NaiveDateTime::parse_from_str(raw.get(..19)?, "%Y:%m:%d %H:%M:%S").ok()?;
    let rest = raw[19..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    Some((naive, if rest.is_empty() { None } else { Some(parse_utc_offset(rest)?) }))
}

/// Parses a UTC offset such as `-03:00`, `+0100`, `+1`, `Z` or `UTC`.
pub fn parse_utc_offset(raw: &str) -> Option<FixedOffset> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("z") || raw.eq_ignore_ascii_case("utc") {
        return FixedOffset::east_opt(0);
    }
    let sign = match raw.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits = raw[1..].replace(':', "");
    if digits.is_empty() || digits.len() > 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = if digits.len() <= 2 { (&digits[..], "0") } else { digits.split_at(digits.len() - 2) };
    let (hours, minutes): (i32, i32) = (hours.parse().ok()?, minutes.parse().ok()?);
    if hours > 14 || minutes > 59 {
        return None;
    }
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// Picks a capture time from exiftool's tab-separated `-T` output for the
/// tags `QuickTime:CreationDate`, `EXIF:DateTimeOriginal`,
/// `EXIF:OffsetTimeOriginal`, `QuickTime:CreateDate`,
/// `QuickTime:MediaCreateDate`, in that order (`-` for a missing tag).
///
/// Zone-qualified dates come first. QuickTime's `CreateDate` is UTC by the
/// format's spec — phones and DJI cameras both follow it — so it is a real
/// moment but says nothing about the zone. A bare EXIF date is the camera's
/// wall clock in an unknown zone.
fn capture_from_exiftool_row(row: &str) -> Option<CaptureTime> {
    let fields: Vec<Option<&str>> =
        row.trim_end_matches(['\r', '\n']).split('\t').map(|f| Some(f.trim()).filter(|f| *f != "-" && !f.is_empty())).collect();
    let field = |i: usize| fields.get(i).copied().flatten();

    if let Some((naive, Some(zone))) = field(0).and_then(parse_exif_datetime) {
        let utc_secs = zone.from_local_datetime(&naive).single()?.timestamp();
        return Some(CaptureTime::Instant { utc_secs, zone: Some(zone) });
    }
    let original = field(1).and_then(parse_exif_datetime);
    let original_zone = original.and_then(|(_, zone)| zone).or_else(|| field(2).and_then(parse_utc_offset));
    if let (Some((naive, _)), Some(zone)) = (original, original_zone) {
        let utc_secs = zone.from_local_datetime(&naive).single()?.timestamp();
        return Some(CaptureTime::Instant { utc_secs, zone: Some(zone) });
    }
    for i in [3, 4] {
        if let Some((naive, zone)) = field(i).and_then(parse_exif_datetime) {
            let utc_secs = naive.and_utc().timestamp() - zone.map_or(0, |z| i64::from(z.local_minus_utc()));
            return Some(CaptureTime::Instant { utc_secs, zone });
        }
    }
    original.map(|(naive, _)| CaptureTime::WallClock(naive))
}

fn exiftool_capture(path: &Path) -> Option<CaptureTime> {
    let out = Command::new("exiftool")
        .args(["-T", "-QuickTime:CreationDate", "-EXIF:DateTimeOriginal", "-EXIF:OffsetTimeOriginal"])
        .args(["-QuickTime:CreateDate", "-QuickTime:MediaCreateDate"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    capture_from_exiftool_row(&String::from_utf8_lossy(&out.stdout))
}

/// Best-known capture time: a Takeout sidecar JSON's moment, then the file's
/// own metadata via `exiftool`, then filesystem mtime. The zone always comes
/// from the file's metadata, since the sidecar doesn't record one.
pub fn capture_time(path: &Path) -> Result<CaptureTime, Box<dyn std::error::Error>> {
    let embedded = exiftool_capture(path);
    if let Some(secs) = takeout_sidecar_time(path) {
        let utc_secs = i64::try_from(secs).map_err(|_| "sidecar timestamp is out of range")?;
        return Ok(CaptureTime::Instant { utc_secs, zone: embedded.and_then(|c| c.zone()) });
    }
    if let Some(capture) = embedded {
        return Ok(capture);
    }
    let mtime = fs::metadata(path)?.modified()?.duration_since(UNIX_EPOCH)?.as_secs();
    Ok(CaptureTime::Instant { utc_secs: i64::try_from(mtime)?, zone: None })
}

/// The zone most of `captures` were taken in, used to label the ones whose
/// metadata has no zone: a drone or action camera filmed alongside phones
/// was almost always in the same place.
fn most_common_zone(captures: &[CaptureTime]) -> Option<FixedOffset> {
    let mut counts: Vec<(FixedOffset, usize)> = Vec::new();
    for zone in captures.iter().filter_map(CaptureTime::zone) {
        match counts.iter_mut().find(|(z, _)| *z == zone) {
            Some((_, n)) => *n += 1,
            None => counts.push((zone, 1)),
        }
    }
    counts.into_iter().max_by_key(|(_, n)| *n).map(|(zone, _)| zone)
}

/// Stable "YYYY-MM" key for detecting month boundaries.
pub fn month_key(time: &DateTime<FixedOffset>) -> String {
    time.format("%Y-%m").to_string()
}

/// Human-readable "Month Year" label, e.g. "August 2026".
pub fn month_label(time: &DateTime<FixedOffset>) -> String {
    time.format("%B %Y").to_string()
}

/// "DD/MM/YYYY HH:MM" caption for a single clip, e.g. "01/08/2026 14:45".
pub fn day_time_label(time: &DateTime<FixedOffset>) -> String {
    time.format("%d/%m/%Y %H:%M").to_string()
}

#[derive(Debug, Clone)]
pub struct MediaItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub capture_secs: i64,
    pub size_bytes: u64,
    pub month_key: String,
    pub month_label: String,
    pub day_time_label: String,
}

/// The items in capture order, and how the ones without a zone in their
/// metadata were placed.
pub struct LoadedMedia {
    pub items: Vec<MediaItem>,
    /// How many items had no zone in their metadata.
    pub zoneless: usize,
    /// The zone those items are shown in; `None` is this computer's zone.
    pub fallback_zone: Option<FixedOffset>,
}

/// Loads and orders `paths`. Each item is labeled in the zone its metadata
/// records; one without a zone is labeled in `zone_override` if given, else
/// in the zone most other items record, else in this computer's zone.
pub fn load_items(
    paths: &[PathBuf],
    zone_override: Option<FixedOffset>,
) -> Result<LoadedMedia, Box<dyn std::error::Error>> {
    let captures = paths.iter().map(|p| capture_time(p)).collect::<Result<Vec<_>, _>>()?;
    let fallback_zone = zone_override.or_else(|| most_common_zone(&captures));
    let mut items = Vec::with_capacity(paths.len());
    for (path, capture) in paths.iter().zip(&captures) {
        let time = capture.resolve(fallback_zone).ok_or_else(|| format!("capture time of {path:?} is not a valid date"))?;
        let kind = media_kind(path).ok_or_else(|| format!("unrecognized media extension: {path:?}"))?;
        items.push(MediaItem {
            path: path.clone(),
            kind,
            capture_secs: time.timestamp(),
            size_bytes: fs::metadata(path)?.len(),
            month_key: month_key(&time),
            month_label: month_label(&time),
            day_time_label: day_time_label(&time),
        });
    }
    items.sort_by_key(|i| i.capture_secs);
    let zoneless = captures.iter().filter(|c| c.zone().is_none()).count();
    Ok(LoadedMedia { items, zoneless, fallback_zone })
}

/// Indices (into `items`) where a new month begins, in order, including index 0.
pub fn month_boundaries(items: &[MediaItem]) -> Vec<usize> {
    let mut boundaries = Vec::new();
    let mut last_month: Option<&str> = None;
    for (i, item) in items.iter().enumerate() {
        if last_month != Some(item.month_key.as_str()) {
            boundaries.push(i);
            last_month = Some(&item.month_key);
        }
    }
    boundaries
}

/// Splits `items` into contiguous, chronologically-ordered batches of at most
/// `max_bytes` each; a single item larger than `max_bytes` becomes its own batch.
pub fn group_into_batches(items: &[MediaItem], max_bytes: u64) -> Vec<Vec<usize>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes: u64 = 0;
    for (i, item) in items.iter().enumerate() {
        if !current.is_empty() && current_bytes + item.size_bytes > max_bytes {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current.push(i);
        current_bytes += item.size_bytes;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn item(capture_secs: i64, size_bytes: u64, month_key: &str) -> MediaItem {
        MediaItem {
            path: PathBuf::from("x.mp4"),
            kind: MediaKind::Video,
            capture_secs,
            size_bytes,
            month_key: month_key.to_string(),
            month_label: month_key.to_string(),
            day_time_label: String::new(),
        }
    }

    fn zone(hours: i32) -> FixedOffset {
        FixedOffset::east_opt(hours * 3600).unwrap()
    }

    // Rows exiftool printed for real files: a DJI drone clip, an iPhone video,
    // an iPhone HEIC photo, and an Android video, all shot at 19:30-20:12 in
    // UTC-03:00.
    const DJI_ROW: &str = "-\t-\t-\t2026:12:10 22:30:28\t2026:12:10 22:30:28\r\n";
    const IPHONE_VIDEO_ROW: &str = "2026:12:10 20:11:57-03:00\t-\t-\t2026:12:10 23:11:58\t2026:12:10 23:11:58\r\n";
    const IPHONE_PHOTO_ROW: &str = "-\t2026:12:10 20:11:35\t-03:00\t-\t-\r\n";

    fn label(capture: CaptureTime, fallback: Option<FixedOffset>) -> String {
        day_time_label(&capture.resolve(fallback).unwrap())
    }

    #[test]
    fn day_time_label_formats_in_the_given_zone() {
        let time = zone(-3).with_ymd_and_hms(2026, 8, 1, 14, 45, 0).unwrap();
        assert_eq!(day_time_label(&time), "01/08/2026 14:45");
        assert_eq!(month_label(&time), "August 2026");
    }

    #[test]
    fn quicktime_create_date_is_read_as_utc() {
        let capture = capture_from_exiftool_row(DJI_ROW).unwrap();
        let utc = Utc.with_ymd_and_hms(2026, 12, 10, 22, 30, 28).unwrap().timestamp();
        assert_eq!(capture, CaptureTime::Instant { utc_secs: utc, zone: None });
        assert_eq!(label(capture, Some(zone(-3))), "10/12/2026 19:30");
    }

    #[test]
    fn zoned_creation_date_wins_and_keeps_its_zone() {
        let capture = capture_from_exiftool_row(IPHONE_VIDEO_ROW).unwrap();
        assert_eq!(capture.zone(), Some(zone(-3)));
        assert_eq!(label(capture, Some(zone(1))), "10/12/2026 20:11");
    }

    #[test]
    fn exif_original_with_offset_is_a_moment_in_that_zone() {
        let capture = capture_from_exiftool_row(IPHONE_PHOTO_ROW).unwrap();
        let utc = Utc.with_ymd_and_hms(2026, 12, 10, 23, 11, 35).unwrap().timestamp();
        assert_eq!(capture, CaptureTime::Instant { utc_secs: utc, zone: Some(zone(-3)) });
    }

    #[test]
    fn photo_and_video_from_the_same_moment_sort_together() {
        let photo = capture_from_exiftool_row(IPHONE_PHOTO_ROW).unwrap().resolve(None).unwrap();
        let video = capture_from_exiftool_row(IPHONE_VIDEO_ROW).unwrap().resolve(None).unwrap();
        assert_eq!(video.timestamp() - photo.timestamp(), 22);
    }

    #[test]
    fn bare_exif_original_is_wall_clock_in_the_fallback_zone() {
        let capture = capture_from_exiftool_row("-\t2026:07:04 09:15:00\t-\t-\t-").unwrap();
        assert!(matches!(capture, CaptureTime::WallClock(_)));
        assert_eq!(label(capture, Some(zone(9))), "04/07/2026 09:15");
    }

    #[test]
    fn unset_camera_clock_is_ignored() {
        assert_eq!(capture_from_exiftool_row("-\t-\t-\t0000:00:00 00:00:00\t0000:00:00 00:00:00"), None);
    }

    #[test]
    fn most_common_zone_labels_zoneless_clips() {
        let captures: Vec<CaptureTime> =
            [DJI_ROW, IPHONE_VIDEO_ROW, IPHONE_PHOTO_ROW].iter().map(|r| capture_from_exiftool_row(r).unwrap()).collect();
        assert_eq!(most_common_zone(&captures), Some(zone(-3)));
        assert_eq!(most_common_zone(&captures[..1]), None);
    }

    #[test]
    fn parse_utc_offset_accepts_common_spellings() {
        assert_eq!(parse_utc_offset("-03:00"), Some(zone(-3)));
        assert_eq!(parse_utc_offset("+0100"), Some(zone(1)));
        assert_eq!(parse_utc_offset("+1"), Some(zone(1)));
        assert_eq!(parse_utc_offset("+05:30"), FixedOffset::east_opt(5 * 3600 + 1800));
        assert_eq!(parse_utc_offset("UTC"), Some(zone(0)));
        assert_eq!(parse_utc_offset("Z"), Some(zone(0)));
        assert_eq!(parse_utc_offset("03:00"), None);
        assert_eq!(parse_utc_offset("+15"), None);
    }

    #[test]
    fn month_boundaries_marks_first_item_and_each_transition() {
        let items = vec![item(1, 1, "2026-01"), item(2, 1, "2026-01"), item(3, 1, "2026-02"), item(4, 1, "2026-02")];
        assert_eq!(month_boundaries(&items), vec![0, 2]);
    }

    #[test]
    fn group_into_batches_respects_size_threshold() {
        let items = vec![item(1, 40, "2026-01"), item(2, 40, "2026-01"), item(3, 40, "2026-01"), item(4, 40, "2026-01")];
        let batches = group_into_batches(&items, 100);
        assert_eq!(batches, vec![vec![0, 1], vec![2, 3]]);
    }

    #[test]
    fn group_into_batches_oversized_item_gets_its_own_batch() {
        let items = vec![item(1, 10, "2026-01"), item(2, 500, "2026-01"), item(3, 10, "2026-01")];
        let batches = group_into_batches(&items, 100);
        assert_eq!(batches, vec![vec![0], vec![1], vec![2]]);
    }

    #[test]
    fn extract_json_number_reads_quoted_timestamp() {
        let body = r#"{"photoTakenTime":{"timestamp":"1734000000","formatted":"x"}}"#;
        assert_eq!(extract_json_number(body, "timestamp"), Some(1734000000));
    }

    #[test]
    fn extract_nested_json_number_prefers_scoped_key_over_earlier_match() {
        let body = r#"{"creationTime":{"timestamp":"1999999999","formatted":"x"},"photoTakenTime":{"timestamp":"1734000000","formatted":"y"}}"#;
        assert_eq!(extract_nested_json_number(body, "photoTakenTime", "timestamp"), Some(1734000000));
    }
}
