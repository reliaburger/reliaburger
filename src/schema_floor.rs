//! Reading a JSON file this node wrote itself: the schema floor.
//!
//! The upgrade marker, the upgrade boot pointer and the OS update state
//! are written by one release and read by the next, in both directions: a
//! self-upgrade's new binary reads what the old one wrote, and after a
//! revert the old one reads what the new one updated. So a reader can't
//! insist on its own number. Each of these files carries a `schema`
//! number, and a reader has a floor: it refuses a number below the oldest
//! one it still reads, and reads everything from there up. A file from a
//! later release only ever gains fields (the types ignore fields they
//! don't know), so a higher number is read too, and refused only if it
//! doesn't decode. Either refusal says the number found and the numbers
//! read; the caller adds the file's path.
//!
//! The floor rule has another half, which nothing here can check: a field
//! never changes its meaning under the same name. A reader below the
//! writer's number decodes the field as it always did, so a changed
//! meaning (another unit, another set of values under the old type) is
//! misread silently, with no refusal to notice. A release that needs a
//! new meaning adds a field with a new name and leaves the old one as it
//! was; if it can't, it raises the floor's `oldest`, and older files are
//! refused by number.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The schema numbers a reader accepts for one file: its own (`current`,
/// which it also writes) back to the `oldest` it still reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaFloor {
    /// The lowest number this binary reads.
    pub oldest: u32,
    /// The number this binary writes.
    pub current: u32,
}

impl std::fmt::Display for SchemaFloor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.oldest == self.current {
            write!(f, "schema {}", self.current)
        } else {
            write!(f, "schemas {} to {}", self.oldest, self.current)
        }
    }
}

impl SchemaFloor {
    /// Decode `bytes` as a `T`, or say why this binary can't read them.
    ///
    /// The document must be a JSON object with a `schema` number at or
    /// above the floor. A `T` that ignores unknown fields then reads any
    /// higher number whose known fields still decode.
    pub fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, String> {
        let document: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| format!("not JSON: {e}"))?;
        let Some(found) = document.get("schema").and_then(serde_json::Value::as_u64) else {
            return Err(format!("no schema number (this Bun reads {self})"));
        };
        if found < u64::from(self.oldest) {
            return Err(format!(
                "schema {found} is older than this Bun reads ({self})"
            ));
        }
        // From the bytes, not the parsed document: the error then names
        // the line and column.
        serde_json::from_slice(bytes)
            .map_err(|e| format!("schema {found} (this Bun reads {self}): {e}"))
    }
}

/// What setting a file aside did: the answer of `POST
/// /v1/upgrade/marker/set-aside` and `POST /v1/os/state/set-aside`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAside {
    /// The file this Bun couldn't read, under the name it had.
    pub file: String,
    /// Where it is now: the same directory, under a new name.
    pub moved_to: String,
    /// Why this Bun couldn't read it.
    pub reason: String,
}

/// The name [`set_aside`] gives `path` at `now`: the same name with
/// `.set-aside-<UTC time>` after it, as in
/// `marker.json.set-aside-20270102T101500Z`.
fn set_aside_name(path: &Path, now: std::time::SystemTime) -> PathBuf {
    let stamp = jiff::Timestamp::try_from(now)
        .map(|at| at.strftime("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|_| "unknown-time".to_string());
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".set-aside-{stamp}"));
    path.with_file_name(name)
}

/// Move `path`, a file this Bun can't read, to a new name beside it, and
/// answer that name. The bytes aren't read, rewritten or deleted.
///
/// Only an admin's explicit request gets here (`relish upgrade set-aside`,
/// `relish os set-aside`). Bun never does this by itself: moving a record
/// it can't read aside and carrying on is what #3491 and #3492 were. No
/// reader opens the new name, so the file stays out of the way until a
/// person moves it back. A name that is taken (a second request within the
/// same second) is refused, never overwritten. Blocking: run it off the
/// runtime.
pub fn set_aside(path: &Path, now: std::time::SystemTime) -> std::io::Result<PathBuf> {
    let moved_to = set_aside_name(path, now);
    if moved_to.symlink_metadata().is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is there already", moved_to.display()),
        ));
    }
    std::fs::rename(path, &moved_to)?;
    // The rename is the whole change: make it durable like one. A sync
    // that fails leaves the move done, so it isn't an error.
    if let Some(directory) = path.parent()
        && let Ok(directory) = std::fs::File::open(directory)
    {
        let _ = directory.sync_all();
    }
    Ok(moved_to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Record {
        schema: u32,
        name: String,
    }

    const FLOOR: SchemaFloor = SchemaFloor {
        oldest: 2,
        current: 3,
    };

    #[test]
    fn its_own_number_and_the_floor_are_read() {
        for schema in [2, 3] {
            let bytes = format!(r#"{{"schema":{schema},"name":"a"}}"#);
            let record: Record = FLOOR.decode(bytes.as_bytes()).unwrap();
            assert_eq!(record.schema, schema);
        }
    }

    #[test]
    fn a_number_below_the_floor_is_refused_with_both_numbers() {
        let error = FLOOR
            .decode::<Record>(br#"{"schema":1,"name":"a"}"#)
            .unwrap_err();
        assert_eq!(
            error,
            "schema 1 is older than this Bun reads (schemas 2 to 3)"
        );
    }

    #[test]
    fn a_higher_number_is_read_when_its_known_fields_decode() {
        let record: Record = FLOOR
            .decode(br#"{"schema":9,"name":"a","added_later":true}"#)
            .unwrap();
        assert_eq!(record.name, "a");
    }

    #[test]
    fn a_higher_number_that_does_not_decode_names_the_number_found() {
        let error = FLOOR
            .decode::<Record>(br#"{"schema":9,"name":{"first":"a"}}"#)
            .unwrap_err();
        assert!(
            error.starts_with("schema 9 (this Bun reads schemas 2 to 3): invalid type: map"),
            "{error}"
        );
    }

    #[test]
    fn a_file_with_no_number_or_no_json_is_refused() {
        let one = SchemaFloor {
            oldest: 1,
            current: 1,
        };
        assert_eq!(
            one.decode::<Record>(br#"{"name":"a"}"#).unwrap_err(),
            "no schema number (this Bun reads schema 1)"
        );
        assert!(
            one.decode::<Record>(b"\0\0\0")
                .unwrap_err()
                .starts_with("not JSON: ")
        );
    }

    /// 2 January 2027, 10:15:00 UTC.
    fn at() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_798_884_900)
    }

    #[test]
    fn a_file_set_aside_keeps_its_bytes_under_a_dated_name_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker.json");
        std::fs::write(&path, b"\0not ours to judge").unwrap();

        let moved_to = set_aside(&path, at()).unwrap();

        assert_eq!(
            moved_to,
            dir.path().join("marker.json.set-aside-20270102T101500Z")
        );
        assert!(!path.exists());
        assert_eq!(std::fs::read(&moved_to).unwrap(), b"\0not ours to judge");
    }

    /// A second move to a name that is taken would overwrite the first
    /// file set aside: it is refused, and both files stay.
    #[test]
    fn a_name_that_is_taken_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("os-update.json");
        std::fs::write(&path, b"first").unwrap();
        let first = set_aside(&path, at()).unwrap();
        std::fs::write(&path, b"second").unwrap();

        let error = set_aside(&path, at()).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
    }
}
