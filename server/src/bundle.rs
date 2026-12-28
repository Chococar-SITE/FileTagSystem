//! Items of a storage as one ZIP archive, made while it is sent (§9.10):
//! nothing is kept but the archive's index, which comes at its end. Stored, not
//! compressed: most of what is large is compressed already.
//!
//! Our own few lines rather than the `zip` crate: that takes many times the
//! memory for the index, and finishes the archive when the reader has gone.

use crate::disk::look;
use crate::error::{Error, Result};
use crate::models::Action;
use crate::perm::Resolver;
use crate::storage::{open_permitted, FileInfo, Provider};
use filetag_shared::paths::file_name;
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::rc::Rc;
use time::{OffsetDateTime, UtcOffset};

/// Sizes and offsets from here on need the ZIP64 form.
const BIG: u64 = u32::MAX as u64;
/// Bytes of the index, the one thing that grows: some 200,000 items.
const INDEX_LIMIT: usize = 32 << 20;
/// Items named in the note at the end; the others are counted.
const NOTED: usize = 1000;
const NOTE: &str = "沒有下載到的項目.txt";

/// Writes `items`, which the caller has checked and which are all in one
/// folder, with everything in them that `rules` lets one read. That is asked
/// again and again, since this may take hours; its error ends the archive.
///
/// `title` stands for the name of the storage's root, `offset` is the reader's
/// time zone: ZIP keeps local times.
pub fn pack(
    prov: &dyn Provider,
    items: Vec<FileInfo>,
    title: &str,
    offset: UtcOffset,
    rules: impl Fn() -> Result<Rc<Resolver>>,
    out: impl Write,
) -> Result<()> {
    let mut zip = Zip::new(out, offset);
    let mut missed = Missed::default();
    // Folders that links led to. Each is gone through once, or a few links
    // would make an endless archive of a small folder.
    let mut linked = HashSet::new();
    let items = named(items, title);
    let mut note = NOTE.to_string();
    while items.iter().any(|(name, _)| *name == note) {
        note.insert(0, '_');
    }
    // An explicit stack, as in the scanner: folders may be very deep.
    let mut open = vec![Folder {
        place: String::new(),
        real: None,
        items: items.into_iter(),
    }];
    while let Some(folder) = open.last_mut() {
        let Some((name, item)) = folder.items.next() else {
            open.pop();
            continue;
        };
        let place = format!("{}{name}", folder.place);
        if zip.index.len() > INDEX_LIMIT {
            missed.rest = true;
            break;
        }
        // The format allows for 64 KiB, with some other data.
        if place.len() > 65_000 {
            missed.add(&place[..place.floor_char_boundary(200)], "路徑太長");
            continue;
        }
        let rules = rules()?;
        let may_read = |fi: &FileInfo| rules.check_item(fi, Action::Read);
        if !item.is_dir {
            match look(|| open_permitted(prov, &item.path, may_read)) {
                Ok((file, fi)) => {
                    let size = fi.size.max(0) as u64;
                    if !zip.file(&place, fi.modified, file, size)? {
                        must_be_there(prov)?;
                        missed.add(&place, "讀取中斷，內容不完整");
                    }
                }
                Err(Error::Forbidden(_)) => {} // as in a listing
                Err(e) => missed.add(&place, reason(prov, e)?),
            }
            continue;
        }
        let place = place + "/";
        // Of a folder merely on the way to something readable, only the name.
        zip.folder(&place, item.modified.filter(|_| may_read(&item)))?;
        if let Some(real) = &item.real {
            let around = |f: &Folder| f.real.as_ref().is_some_and(|r| r.starts_with(real));
            if open.iter().any(around) || !linked.insert(real.clone()) {
                missed.add(&place, "指向其他資料夾的連結，沒有重複收錄");
                continue;
            }
        }
        match look(|| prov.list_dir(&item.path)) {
            Ok(mut items) => {
                items.retain(|e| rules.can_see_item(e));
                open.push(Folder {
                    place,
                    real: Some(item.real.unwrap_or(item.path)),
                    items: named(items, title).into_iter(),
                });
            }
            Err(e) => missed.add(&place, reason(prov, e)?),
        }
    }
    if let Some(text) = missed.text() {
        let now = Some(OffsetDateTime::now_utc());
        zip.file(&note, now, text.as_bytes(), text.len() as u64)?;
    }
    zip.finish()
}

/// A folder being gone through.
struct Folder {
    /// Its path in the archive.
    place: String,
    /// Its path in the storage, without links.
    real: Option<String>,
    items: std::vec::IntoIter<(String, FileInfo)>,
}

/// The items with their names in the archive, each of them only once.
fn named(items: Vec<FileInfo>, title: &str) -> Vec<(String, FileInfo)> {
    let mut taken = HashSet::new();
    // How often a name was wanted: counting from the start each time would take
    // for ever in a folder made for that.
    let mut wanted = HashMap::new();
    let name_of = |item: FileInfo| {
        let plain = safe(match file_name(&item.path) {
            "" => title,
            name => name,
        });
        let mut name = plain.clone();
        while !taken.insert(name.clone()) {
            let n = wanted.entry(plain.clone()).or_insert(1);
            *n += 1;
            name = format!("{n}_{plain}");
        }
        (name, item)
    };
    items.into_iter().map(name_of).collect()
}

/// A name that is one everywhere. On Windows `..\x` and `C:x` would lead out of
/// the folder one unpacks to, dots and spaces at the end are dropped, and its
/// Explorer gives up at the other characters.
fn safe(name: &str) -> String {
    let kept = name.trim_end_matches(['.', ' ']);
    let odd = |c: char| c.is_control() || "/\\:*?\"<>|".contains(c);
    kept.replace(odd, "_") + &"_".repeat(name.len() - kept.len())
}

/// That the disk or the NAS is gone is no reason for one item to be missing,
/// but the end of the archive.
fn must_be_there(prov: &dyn Provider) -> Result<()> {
    look(|| prov.stat("")).map(drop)
}

/// Why an item is not in the archive.
fn reason(prov: &dyn Provider, e: Error) -> Result<&'static str> {
    match e {
        // Or a program on the NAS keeps this one file to itself.
        Error::Conflict(_) => must_be_there(prov).map(|()| "無法讀取"),
        Error::NotFound => Ok("已經不在了"),
        Error::Io(e) if e.kind() == ErrorKind::PermissionDenied => Ok("伺服器程式沒有權限讀取"),
        _ => Ok("無法讀取"),
    }
}

/// What the archive lacks although its reader may have it.
#[derive(Default)]
struct Missed {
    lines: String,
    count: usize,
    /// There was no more room.
    rest: bool,
}

impl Missed {
    fn add(&mut self, place: &str, why: &str) {
        self.count += 1;
        if self.count <= NOTED {
            self.lines.push_str(&format!("{place}：{why}\n"));
        }
    }

    fn text(self) -> Option<String> {
        if self.count == 0 && !self.rest {
            return None;
        }
        let mut text = String::from("這個壓縮檔並不完整，缺少下列內容：\n\n") + &self.lines;
        if self.count > NOTED {
            text += &format!("以及另外 {} 個項目\n", self.count - NOTED);
        }
        if self.rest {
            text += "項目太多，後面的都沒有收錄；請分成幾次下載\n";
        }
        Some(text)
    }
}

/// Writes the ZIP format (PKWARE's APPNOTE) to something that only goes on.
struct Zip<W> {
    out: W,
    /// Bytes written so far.
    at: u64,
    index: Vec<u8>,
    entries: u64,
    offset: UtcOffset,
    buf: Vec<u8>,
}

impl<W: Write> Zip<W> {
    fn new(out: W, offset: UtcOffset) -> Self {
        Zip {
            out,
            at: 0,
            index: Vec::new(),
            entries: 0,
            offset,
            buf: vec![0; 64 << 10],
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.at += bytes.len() as u64;
        self.out.write_all(bytes)
    }

    fn folder(&mut self, name: &str, modified: Option<OffsetDateTime>) -> io::Result<()> {
        let start = self.at;
        let entry = Entry::new(name, modified, self.offset, None);
        self.write(&entry.local())?;
        self.entries += 1;
        entry.index(&mut self.index, start, 0, 0);
        Ok(())
    }

    /// Adds the first `size` bytes of `data`: what is appended meanwhile might
    /// never end. Were they all there?
    fn file(
        &mut self,
        name: &str,
        modified: Option<OffsetDateTime>,
        mut data: impl Read,
        size: u64,
    ) -> io::Result<bool> {
        let whole = self.copy(name, modified, &mut data, size);
        // A network disk may hang here as well.
        look(|| drop(data));
        whole
    }

    fn copy(
        &mut self,
        name: &str,
        modified: Option<OffsetDateTime>,
        data: &mut dyn Read,
        size: u64,
    ) -> io::Result<bool> {
        let start = self.at;
        let entry = Entry::new(name, modified, self.offset, Some(size));
        self.write(&entry.local())?;
        let mut crc = crc32fast::Hasher::new();
        let mut left = size;
        while left > 0 {
            let most = left.min(self.buf.len() as u64) as usize;
            let n = match look(|| data.read(&mut self.buf[..most])) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            crc.update(&self.buf[..n]);
            self.out.write_all(&self.buf[..n])?;
            self.at += n as u64;
            left -= n as u64;
        }
        let (crc, sent) = (crc.finalize(), size - left);
        // Only now is the checksum known: it follows the data.
        let mut end = b"PK\x07\x08".to_vec();
        end.extend(crc.to_le_bytes());
        for size in [sent, sent] {
            match entry.big {
                true => end.extend(size.to_le_bytes()),
                false => end.extend((size as u32).to_le_bytes()),
            }
        }
        self.write(&end)?;
        self.entries += 1;
        entry.index(&mut self.index, start, crc, sent);
        Ok(left == 0)
    }

    fn finish(mut self) -> Result<()> {
        let index = std::mem::take(&mut self.index);
        let (start, size) = (self.at, index.len() as u64);
        self.write(&index)?;
        let mut end = Vec::new();
        if self.entries >= u16::MAX as u64 || start >= BIG {
            end.extend(b"PK\x06\x06");
            end.extend(44u64.to_le_bytes()); // what follows of this record
            end.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            for n in [self.entries, self.entries, size, start] {
                end.extend(n.to_le_bytes());
            }
            end.extend(b"PK\x06\x07\0\0\0\0");
            end.extend(self.at.to_le_bytes());
            end.extend(1u32.to_le_bytes());
        }
        let entries = self.entries.min(u16::MAX as u64) as u16;
        end.extend(b"PK\x05\x06\0\0\0\0");
        end.extend(entries.to_le_bytes());
        end.extend(entries.to_le_bytes());
        end.extend((size as u32).to_le_bytes());
        end.extend((start.min(BIG) as u32).to_le_bytes());
        end.extend([0, 0]);
        self.write(&end)?;
        Ok(self.out.flush()?)
    }
}

/// What the archive says about an item, before its data and in the index.
struct Entry<'a> {
    name: &'a str,
    is_dir: bool,
    big: bool,
    /// Time and date as in DOS.
    dos: [u8; 4],
    /// The exact time, in an extra field that Unix and 7-Zip know.
    stamp: Vec<u8>,
}

impl<'a> Entry<'a> {
    fn new(
        name: &'a str,
        modified: Option<OffsetDateTime>,
        offset: UtcOffset,
        size: Option<u64>,
    ) -> Self {
        let unix = modified.and_then(|m| i32::try_from(m.unix_timestamp()).ok());
        let mut stamp = Vec::new();
        if let Some(unix) = unix {
            stamp.extend(b"UT\x05\0\x01");
            stamp.extend(unix.to_le_bytes());
        }
        let local = modified.and_then(|m| m.checked_to_offset(offset));
        let local = local.filter(|t| (1980..2108).contains(&t.year()));
        let (date, time) = local.map_or((0x21, 0), |t| {
            let date = (t.year() as u16 - 1980) << 9 | (t.month() as u16) << 5 | t.day() as u16;
            let time = (t.hour() as u16) << 11 | (t.minute() as u16) << 5 | (t.second() as u16 / 2);
            (date, time)
        });
        let ([a, b], [c, d]) = (time.to_le_bytes(), date.to_le_bytes());
        Entry {
            name,
            is_dir: size.is_none(),
            big: size.is_some_and(|s| s >= BIG),
            dos: [a, b, c, d],
            stamp,
        }
    }

    fn local(&self) -> Vec<u8> {
        let mut out = b"PK\x03\x04".to_vec();
        let mut extra = self.stamp.clone();
        if self.big {
            // The sizes follow the data, in the long form.
            extra.extend(b"\x01\0\x10\0");
            extra.extend([0; 16]);
        }
        self.common(&mut out, 0, if self.big { u32::MAX } else { 0 }, &extra);
        out.extend(self.name.as_bytes());
        out.extend(extra);
        out
    }

    fn index(&self, out: &mut Vec<u8>, start: u64, crc: u32, size: u64) {
        let mut extra = self.stamp.clone();
        let sizes: &[u64] = if self.big { &[size, size] } else { &[] };
        let far = (start >= BIG).then_some(start);
        let long: Vec<u64> = sizes.iter().copied().chain(far).collect();
        if !long.is_empty() {
            extra.extend(1u16.to_le_bytes());
            extra.extend((long.len() as u16 * 8).to_le_bytes());
            long.iter().for_each(|n| extra.extend(n.to_le_bytes()));
        }
        // Folder or file, with the usual rights, as Unix has it; and for DOS.
        let kind: u32 = match self.is_dir {
            true => 0o40755 << 16 | 0x10,
            false => 0o100644 << 16,
        };
        out.extend(b"PK\x01\x02\x2d\x03");
        let size = if self.big { u32::MAX } else { size as u32 };
        self.common(out, crc, size, &extra);
        out.extend([0; 6]);
        out.extend(kind.to_le_bytes());
        out.extend((start.min(BIG) as u32).to_le_bytes());
        out.extend(self.name.as_bytes());
        out.extend(extra);
    }

    fn common(&self, out: &mut Vec<u8>, crc: u32, size: u32, extra: &[u8]) {
        // Names are UTF-8; the checksum and sizes of a file follow its data.
        let flags: u16 = if self.is_dir { 0x800 } else { 0x808 };
        // Of the format. 4.5 has ZIP64, which any part of the archive may need.
        out.extend([45, 0]);
        out.extend(flags.to_le_bytes());
        out.extend([0, 0]); // stored
        out.extend(self.dos);
        out.extend(crc.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend((self.name.len() as u16).to_le_bytes());
        out.extend((extra.len() as u16).to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Disks;
    use std::io::{Seek, SeekFrom};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::Duration;
    use tokio::time::timeout;

    fn archive(at: u64, fill: impl FnOnce(&mut Zip<&mut std::fs::File>)) -> std::fs::File {
        let mut file = tempfile::tempfile().unwrap();
        file.seek(SeekFrom::Start(at)).unwrap();
        let mut zip = Zip::new(&mut file, UtcOffset::UTC);
        zip.at = at;
        fill(&mut zip);
        zip.finish().unwrap();
        file
    }

    #[test]
    fn beyond_4_gib_and_65535_entries() {
        // As if so much had been written before, and with a file that was so
        // large when it was opened.
        let file = archive(5 << 30, |zip| {
            let whole = zip.file("large", None, &b"cut short"[..], 5 << 30);
            assert!(!whole.unwrap());
            for i in 0..70_000 {
                zip.folder(&format!("資料夾{i}/"), None).unwrap();
            }
            assert!(zip.file("last", None, &b"all"[..], 3).unwrap());
        });
        let mut zip = zip::ZipArchive::new(io::BufReader::new(file)).unwrap();
        assert_eq!(zip.len(), 70_002);
        for (name, content) in [
            ("large", "cut short"),
            ("last", "all"),
            ("資料夾69999/", ""),
        ] {
            let mut text = String::new();
            zip.by_name(name)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, content);
        }
    }

    /// A file on a disk that stops answering, until its sender is dropped.
    struct Stuck {
        reading: bool,
        dead: Receiver<()>,
    }

    impl Read for Stuck {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.reading {
                let _ = self.dead.recv();
            }
            Ok(buf.len())
        }
    }

    impl Drop for Stuck {
        fn drop(&mut self) {
            let _ = self.dead.recv();
        }
    }

    /// Somebody who takes only so much, and then is gone.
    struct Leaves(usize);

    impl Write for Leaves {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0 = (self.0.checked_sub(data.len())).ok_or(ErrorKind::BrokenPipe)?;
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Reading a file and closing it are looks at the disk, also when nobody
    /// takes the archive any more.
    #[tokio::test]
    async fn a_file_that_hangs() {
        let disk = Disks::new(Duration::from_millis(300)).at("");
        for (reading, takes) in [(true, 1 << 20), (false, 1 << 20), (false, 1000), (false, 0)] {
            let (release, dead) = channel();
            let file = Stuck { reading, dead };
            let packed = disk.run_beside(move || {
                let mut zip = Zip::new(Leaves(takes), UtcOffset::UTC);
                Ok(zip.file("x", None, file, 100_000)?)
            });
            let packed = timeout(Duration::from_secs(5), packed).await;
            drop(release);
            let hangs = matches!(packed, Ok(Err(Error::NotAnswering)));
            assert!(hangs, "reading: {reading}, takes: {takes}, {packed:?}");
        }
    }

    #[test]
    fn times() {
        for (time, dos) in [
            (Some(1_700_000_000), "2023-11-14 22:13:20"),
            (Some(-5), "1980-01-01 00:00:00"),
            (Some(200_000_000_000), "1980-01-01 00:00:00"),
            (None, "1980-01-01 00:00:00"),
        ] {
            let time = time.map(|t| OffsetDateTime::from_unix_timestamp(t).unwrap());
            let file = archive(0, |zip| zip.folder("x/", time).unwrap());
            let mut zip = zip::ZipArchive::new(file).unwrap();
            let at = zip.by_index(0).unwrap().last_modified().unwrap();
            assert_eq!(at.to_string(), dos);
        }
    }

    #[test]
    fn safe_names() {
        for (name, is) in [
            ("第 1 話.txt", "第 1 話.txt"),
            (".hidden", ".hidden"),
            ("..", "__"),
            ("a. ", "a__"),
            ("..\\..\\x", ".._.._x"),
            ("C:/x\n", "C__x_"),
        ] {
            assert_eq!(safe(name), is);
        }
    }

    #[test]
    fn many_names_that_become_the_same() {
        // Told apart only by characters that Windows refuses, or like the
        // names given to those.
        let odd = |i: usize| -> String {
            let digit = |n: usize| b":*?\"<>|\\"[i >> (3 * n) & 7] as char;
            (0..5).map(digit).collect()
        };
        let all = (0..20_000).map(|i| match i % 2 {
            0 => odd(i),
            _ => format!("{i}______"),
        });
        let item = |path| FileInfo {
            path,
            is_dir: false,
            size: 0,
            modified: None,
            real: None,
            via: Vec::new(),
        };
        let start = std::time::Instant::now();
        let named = named(all.map(item).collect(), "");
        assert!(start.elapsed().as_secs() < 5);
        let names: HashSet<_> = named.iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), 20_000);
        assert!(names.iter().all(|name| name.len() < 12));
    }

    #[test]
    fn a_long_list_is_cut() {
        let mut missed = Missed::default();
        for i in 0..NOTED + 5 {
            missed.add(&format!("{i}"), "x");
        }
        assert!(missed
            .text()
            .unwrap()
            .ends_with("999：x\n以及另外 5 個項目\n"));
        assert!(Missed::default().text().is_none());
    }
}
