use super::{
    ArchiveInfo, Extracted, Format, corrupt, entry_error,
    input::Input,
    layout::{EntryKind, Layout},
    output::{Checkpoints, Links, MAX_LINK_TARGET_LEN, OutFile, Output, warn_skipped_link},
    unsupported,
};
use libz_rs_sys::{
    Z_BLOCK, Z_BUF_ERROR, Z_NO_FLUSH, Z_OK, Z_STREAM_END, inflate, inflateEnd, inflateInit2_,
    inflatePrime, inflateSetDictionary, z_stream, zlibVersion,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::c_int,
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
    path::Path,
};

pub static FORMAT: Format = Format {
    name: "zip",
    extensions: &[".zip"],
    sniff: |head| head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06"),
    inspect,
    extract,
};

const BUFFER_LEN: usize = 256 * 1024;
/// Large enough to (usually) hold the whole central directory.
const TAIL_LEN: u64 = 256 * 1024;
const MAX_DIRECTORY_LEN: u64 = 64 * 1024 * 1024;

fn inspect(input: &mut Input) -> io::Result<ArchiveInfo> {
    Ok(info(&read_archive(input)?))
}

fn info(archive: &Archive) -> ArchiveInfo {
    ArchiveInfo::from_sizes(archive.entries.iter().map(|entry| entry.size))
}

fn extract(
    input: &mut Input,
    output: &mut Output,
    checkpoints: &mut Checkpoints,
) -> io::Result<Extracted> {
    let archive = read_archive(input)?;
    if let Some(entry) = archive.entries.iter().find(|entry| !entry.is_supported()) {
        let name = entry.name.escape_debug();
        return Err(unsupported(format!("`{name}` can't be extracted")));
    }
    let layout = Layout::new(
        archive
            .entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.kind)),
    );
    input.set_limit(Some(archive.data_end));

    let State {
        done,
        mut partial,
        mut links,
    }: State = checkpoints.load().unwrap_or_default();
    let mut input_buffer = vec![0; BUFFER_LEN];
    let mut output_buffer = vec![0; BUFFER_LEN];
    let mut previous_end = 0;

    for (index, entry) in archive.entries.iter().enumerate().skip(done) {
        if entry.header_offset < previous_end {
            return Err(unsupported("the zip has overlapping entries"));
        }
        let Some(path) = layout.resolve(&entry.name) else {
            continue;
        };
        match entry.kind {
            EntryKind::Dir => output.create_dir(&path).map_err(entry_error(&entry.name))?,
            EntryKind::Symlink if entry.size > MAX_LINK_TARGET_LEN => {
                warn_skipped_link(&entry.name, "its target is too long");
            }
            EntryKind::Symlink => {
                input.progress_to(entry.header_offset);
                let data_start = read_data_start(input, entry)?;
                let target = read_link_target(
                    input,
                    entry,
                    data_start,
                    &mut input_buffer,
                    &mut output_buffer,
                )?;
                links
                    .add(&entry.name, path, &target)
                    .map_err(entry_error(&entry.name))?;
                previous_end = data_start + entry.compressed_size;
            }
            EntryKind::File if entry.size == 0 && entry.compressed_size == 0 => {
                input.progress_to(entry.header_offset);
                output
                    .create(&path, entry.executable)
                    .map_err(entry_error(&entry.name))?;
            }
            EntryKind::File => {
                input.progress_to(entry.header_offset);
                let reopened = partial
                    .take()
                    .and_then(|partial| EntryWriter::reopen(output, &path, entry, partial));
                let mut writer = match reopened {
                    Some(writer) => writer,
                    None => {
                        let data_start = read_data_start(input, entry)?;
                        EntryWriter::create(output, &path, entry, data_start)
                            .map_err(entry_error(&entry.name))?
                    }
                };
                input.seek(SeekFrom::Start(writer.data_start + writer.consumed))?;
                while writer.consumed < entry.compressed_size {
                    let len = (entry.compressed_size - writer.consumed).min(BUFFER_LEN as u64);
                    let read = input.read(&mut input_buffer[..len as usize])?;
                    if read == 0 {
                        return Err(corrupt("the zip ends inside an entry"));
                    }
                    let checkpoint = Checkpoint {
                        checkpoints,
                        done: index,
                        links: &links,
                    };
                    writer.write(&input_buffer[..read], &mut output_buffer, checkpoint)?;
                }
                previous_end = writer.data_start + entry.compressed_size;
                writer.finish(entry)?;
            }
        }
        if checkpoints.is_due() {
            checkpoints.save(&State {
                done: index + 1,
                partial: None,
                links: &links,
            })?;
        }
    }

    Ok(Extracted {
        info: info(&archive),
        links,
        lone_file: layout.into_lone_file(),
    })
}

fn read_link_target(
    input: &mut Input,
    entry: &Entry,
    data_start: u64,
    input_buffer: &mut [u8],
    output_buffer: &mut [u8],
) -> io::Result<Vec<u8>> {
    let corrupt_entry = || corrupt(format!("`{}` is corrupt", entry.name.escape_debug()));
    input.seek(SeekFrom::Start(data_start))?;
    let mut data = Vec::with_capacity(entry.size as usize);
    let mut inflater = (entry.method == DEFLATED).then(Inflater::new);
    let mut finished = inflater.is_none();
    let mut consumed = 0;

    while consumed < entry.compressed_size {
        let len = (entry.compressed_size - consumed).min(input_buffer.len() as u64);
        let read = input.read(&mut input_buffer[..len as usize])?;
        if read == 0 {
            return Err(corrupt("the zip ends inside an entry"));
        }
        consumed += read as u64;

        let mut chunk = &input_buffer[..read];
        let Some(inflater) = &mut inflater else {
            data.extend_from_slice(chunk);
            continue;
        };
        let output_buffer = &mut output_buffer[..entry.size as usize + 1 - data.len()];
        while !chunk.is_empty() {
            if finished {
                return Err(corrupt("the zip has data after a deflate stream"));
            }
            let step = inflater.inflate(chunk, output_buffer, false)?;
            if step.consumed == 0 && step.produced == 0 {
                return Err(corrupt("the zip has an invalid deflate stream"));
            }
            data.extend_from_slice(&output_buffer[..step.produced]);
            if data.len() as u64 > entry.size {
                return Err(corrupt_entry());
            }
            chunk = &chunk[step.consumed..];
            finished = step.finished;
        }
    }

    if !finished || data.len() as u64 != entry.size || crc32fast::hash(&data) != entry.crc32 {
        return Err(corrupt_entry());
    }
    Ok(data)
}

#[derive(Serialize, Deserialize, Default)]
struct State<L = Links> {
    done: usize,
    partial: Option<PartialEntry>,
    links: L,
}

struct Checkpoint<'a> {
    checkpoints: &'a mut Checkpoints,
    done: usize,
    links: &'a Links,
}

/// An entry that was being extracted.
#[derive(Serialize, Deserialize)]
struct PartialEntry {
    data_start: u64,
    consumed: u64,
    written: u64,
    crc32: u32,
    /// Bits of `last_byte` that are not decompressed yet
    unused_bits: u8,
    last_byte: u8,
}

struct EntryWriter {
    file: OutFile,
    inflater: Option<Inflater>,
    data_start: u64,
    consumed: u64,
    remaining: u64,
    last_byte: u8,
    finished: bool,
}

impl EntryWriter {
    fn create(
        output: &mut Output,
        path: &Path,
        entry: &Entry,
        data_start: u64,
    ) -> io::Result<Self> {
        Ok(Self {
            file: output.create(path, entry.executable)?,
            inflater: (entry.method == DEFLATED).then(Inflater::new),
            data_start,
            consumed: 0,
            remaining: entry.size,
            last_byte: 0,
            finished: false,
        })
    }

    fn reopen(
        output: &mut Output,
        path: &Path,
        entry: &Entry,
        partial: PartialEntry,
    ) -> Option<Self> {
        if partial.consumed > entry.compressed_size {
            return None;
        }

        let file = output.reopen(path, partial.written, Some(partial.crc32))?;
        let inflater = match entry.method {
            DEFLATED => {
                let window = output.read_tail(path, WINDOW_LEN).ok()?;
                Some(Inflater::resume(
                    partial.unused_bits,
                    partial.last_byte,
                    &window,
                )?)
            }
            _ => None,
        };

        Some(Self {
            file,
            inflater,
            data_start: partial.data_start,
            consumed: partial.consumed,
            remaining: entry.size.checked_sub(partial.written)?,
            last_byte: partial.last_byte,
            finished: false,
        })
    }

    fn write(
        &mut self,
        mut input: &[u8],
        buffer: &mut [u8],
        mut checkpoint: Checkpoint,
    ) -> io::Result<()> {
        if self.inflater.is_none() {
            self.file.write_all(input)?;
            self.consumed += input.len() as u64;
            if checkpoint.checkpoints.is_due() {
                self.save(&mut checkpoint, 0)?;
            }
            return Ok(());
        }

        loop {
            let inflater = self.inflater.as_mut().expect("the entry is deflated");
            let due = checkpoint.checkpoints.is_due();
            let room = usize::try_from(self.remaining.saturating_add(1))
                .map_or(buffer.len(), |room| room.min(buffer.len()));
            let step = inflater.inflate(input, &mut buffer[..room], due)?;
            self.remaining = self
                .remaining
                .checked_sub(step.produced as u64)
                .ok_or_else(|| corrupt("the zip has an entry larger than it says"))?;
            self.file.write_all(&buffer[..step.produced])?;
            if let Some(&last) = input[..step.consumed].last() {
                self.last_byte = last;
            }
            self.consumed += step.consumed as u64;
            self.finished = step.finished;
            input = &input[step.consumed..];

            if let Some(bits) = step.boundary.filter(|_| due) {
                self.save(&mut checkpoint, bits)?;
            }
            let stalled = step.consumed == 0 && step.produced == 0;
            if step.finished || (stalled && input.is_empty()) {
                break;
            }
            if stalled {
                return Err(corrupt("the zip has an invalid deflate stream"));
            }
        }

        if !input.is_empty() {
            return Err(corrupt("the zip has data after a deflate stream"));
        }
        Ok(())
    }

    fn save(&mut self, checkpoint: &mut Checkpoint, unused_bits: u8) -> io::Result<()> {
        self.file.flush()?;
        let partial = PartialEntry {
            data_start: self.data_start,
            consumed: self.consumed,
            written: self.file.written(),
            crc32: self.file.crc32(),
            unused_bits,
            last_byte: self.last_byte,
        };
        checkpoint.checkpoints.save(&State {
            done: checkpoint.done,
            partial: Some(partial),
            links: checkpoint.links,
        })
    }

    fn finish(self, entry: &Entry) -> io::Result<()> {
        let complete = self.inflater.is_none() || self.finished;
        let (written, crc32) = self.file.finish()?;
        if !complete || written != entry.size || crc32 != entry.crc32 {
            let name = entry.name.escape_debug();
            return Err(corrupt(format!("`{name}` is corrupt")));
        }
        Ok(())
    }
}

const DIRECTORY_END_SIGNATURE: u32 = 0x0605_4b50;
const DIRECTORY_END_LEN: usize = 22;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_DIRECTORY_END_SIGNATURE: u32 = 0x0606_4b50;
const ZIP64_DIRECTORY_END_LEN: usize = 56;
const DIRECTORY_ENTRY_SIGNATURE: u32 = 0x0201_4b50;
const DIRECTORY_ENTRY_LEN: usize = 46;
const ZIP64_EXTRA_ID: u16 = 0x0001;
const UNICODE_PATH_EXTRA_ID: u16 = 0x7075;
const UNICODE_PATH_VERSION: u8 = 1;
const LOCAL_HEADER_SIGNATURE: u32 = 0x0403_4b50;
const LOCAL_HEADER_LEN: usize = 30;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;
const FLAG_ENCRYPTED: u16 = 1;
const FLAG_UTF8: u16 = 1 << 11;
const HOST_UNIX: u8 = 3;
const HOST_MACOS: u8 = 19;
const FILE_TYPE_MASK: u32 = 0o170_000;
const SYMLINK: u32 = 0o120_000;

/// The central directory.
struct Archive {
    /// Sorted by `header_offset`.
    entries: Vec<Entry>,
    /// Where the central directory starts.
    data_end: u64,
}

struct Entry {
    name: String,
    method: u16,
    encrypted: bool,
    crc32: u32,
    compressed_size: u64,
    size: u64,
    header_offset: u64,
    kind: EntryKind,
    executable: bool,
}

impl Entry {
    fn is_supported(&self) -> bool {
        let stored = self.method == STORED && self.compressed_size == self.size;
        (stored || self.method == DEFLATED) && !self.encrypted
    }
}

fn read_archive(input: &mut Input) -> io::Result<Archive> {
    let invalid = || corrupt("the zip has no valid directory");
    let file_len = input.len();
    let tail_start = file_len.saturating_sub(TAIL_LEN);
    let tail = read_range(input, tail_start..file_len)?;

    let range = locate_directory(&tail, tail_start)
        .filter(|range| range.end - range.start <= MAX_DIRECTORY_LEN)
        .ok_or_else(invalid)?;
    let directory = match range.start.checked_sub(tail_start) {
        Some(start) => tail[start as usize..(range.end - tail_start) as usize].to_vec(),
        None => read_range(input, range.clone())?,
    };

    let mut entries = parse_entries(&directory).ok_or_else(invalid)?;
    entries.sort_by_key(|entry| entry.header_offset);
    Ok(Archive {
        entries,
        data_end: range.start,
    })
}

fn read_range(input: &mut Input, range: Range<u64>) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; (range.end - range.start) as usize];
    input.read_quietly(range.start, &mut bytes)?;
    Ok(bytes)
}

fn locate_directory(tail: &[u8], tail_start: u64) -> Option<Range<u64>> {
    let directory_end = (0..=tail.len().checked_sub(DIRECTORY_END_LEN)?)
        .rev()
        .find(|&at| {
            read_u32(tail, at) == Some(DIRECTORY_END_SIGNATURE)
                && read_u16(tail, at + 20)
                    .is_some_and(|comment| at + DIRECTORY_END_LEN + comment as usize == tail.len())
        })?;

    // Some writers keep real values in the end record even when they also
    // write a ZIP64 record.
    let entries = read_u16(tail, directory_end + 10)?;
    let len = read_u32(tail, directory_end + 12)?;
    let offset = read_u32(tail, directory_end + 16)?;
    let maxed = entries == u16::MAX || len == u32::MAX || offset == u32::MAX;
    let zip64 = directory_end
        .checked_sub(ZIP64_LOCATOR_LEN)
        .filter(|&locator| read_u32(tail, locator) == Some(ZIP64_LOCATOR_SIGNATURE))
        .and_then(|locator| zip64_directory(tail, tail_start, locator));

    let (end, len, start) = match zip64 {
        Some(found) => found,
        None if maxed => return None,
        None => (directory_end, len.into(), offset.into()),
    };

    let end = tail_start + end as u64;
    (end.checked_sub(len)? == start).then_some(start..end)
}

/// The ZIP64 end record's position, directory length and offset.
fn zip64_directory(tail: &[u8], tail_start: u64, locator: usize) -> Option<(usize, u64, u64)> {
    let declared = read_u64(tail, locator + 8)?
        .checked_sub(tail_start)
        .and_then(|at| usize::try_from(at).ok());
    let zip64_end = [locator.checked_sub(ZIP64_DIRECTORY_END_LEN), declared]
        .into_iter()
        .flatten()
        .find(|&at| read_u32(tail, at) == Some(ZIP64_DIRECTORY_END_SIGNATURE))?;
    Some((
        zip64_end,
        read_u64(tail, zip64_end + 40)?,
        read_u64(tail, zip64_end + 48)?,
    ))
}

/// `None` if any entry can't be read.
fn parse_entries(directory: &[u8]) -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut at = 0;
    while at < directory.len() {
        let (entry, next) = parse_entry(directory, at)?;
        entries.push(entry);
        at = next;
    }
    Some(entries)
}

/// The entry at `at` and where the next one starts.
fn parse_entry(directory: &[u8], at: usize) -> Option<(Entry, usize)> {
    if read_u32(directory, at)? != DIRECTORY_ENTRY_SIGNATURE {
        return None;
    }
    let name_len = read_u16(directory, at + 28)? as usize;
    let extra_len = read_u16(directory, at + 30)? as usize;
    let comment_len = read_u16(directory, at + 32)? as usize;

    let name_start = at + DIRECTORY_ENTRY_LEN;
    let extra_start = name_start + name_len;
    let next = extra_start + extra_len + comment_len;
    if next > directory.len() {
        return None;
    }

    let flags = read_u16(directory, at + 8)?;
    let narrow = [
        read_u32(directory, at + 24)?,
        read_u32(directory, at + 20)?,
        read_u32(directory, at + 42)?,
    ];
    let extra = &directory[extra_start..extra_start + extra_len];
    let [size, compressed_size, header_offset] = wide_fields(narrow, extra)?;
    let attributes = read_u32(directory, at + 38)?;
    let unix_mode = matches!(directory[at + 5], HOST_UNIX | HOST_MACOS).then_some(attributes >> 16);

    let name = decode_name(&directory[name_start..extra_start], flags, extra);
    let kind = if unix_mode.is_some_and(|mode| mode & FILE_TYPE_MASK == SYMLINK) {
        EntryKind::Symlink
    } else if name.ends_with(['/', '\\']) {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    let entry = Entry {
        name,
        method: read_u16(directory, at + 10)?,
        encrypted: flags & FLAG_ENCRYPTED != 0,
        crc32: read_u32(directory, at + 16)?,
        compressed_size,
        size,
        header_offset,
        kind,
        executable: unix_mode.is_some_and(|mode| mode & 0o111 != 0),
    };
    Some((entry, next))
}

fn read_data_start(input: &mut Input, entry: &Entry) -> io::Result<u64> {
    input.seek(SeekFrom::Start(entry.header_offset))?;
    let mut header = [0; LOCAL_HEADER_LEN];
    input.read_exact(&mut header)?;
    if read_u32(&header, 0) != Some(LOCAL_HEADER_SIGNATURE) {
        return Err(corrupt("the zip has an invalid entry"));
    }
    let name_len = read_u16(&header, 26).expect("the header is complete");
    let extra_len = read_u16(&header, 28).expect("the header is complete");
    Ok(entry.header_offset + LOCAL_HEADER_LEN as u64 + u64::from(name_len) + u64::from(extra_len))
}

fn decode_name(name: &[u8], flags: u16, extra: &[u8]) -> String {
    if let Some(path) = unicode_path(name, extra) {
        return path.to_owned();
    }
    match str::from_utf8(name) {
        Ok(name) => name.to_owned(),
        Err(_) if flags & FLAG_UTF8 != 0 => String::from_utf8_lossy(name).into_owned(),
        Err(_) => name
            .iter()
            .map(|&byte| match byte {
                0..0x80 => char::from(byte),
                _ => CP437_HIGH[usize::from(byte - 0x80)],
            })
            .collect(),
    }
}

fn unicode_path<'a>(name: &[u8], extra: &'a [u8]) -> Option<&'a str> {
    let [UNICODE_PATH_VERSION, field @ ..] = find_extra(extra, UNICODE_PATH_EXTRA_ID)? else {
        return None;
    };
    let (crc32, path) = field.split_first_chunk()?;
    if u32::from_le_bytes(*crc32) != crc32fast::hash(name) {
        return None;
    }
    str::from_utf8(path).ok()
}

const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ', 'Æ',
    'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú', 'ñ', 'Ñ',
    'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕',
    '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦',
    '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐',
    '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', '≡', '±',
    '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

fn wide_fields(narrow: [u32; 3], extra: &[u8]) -> Option<[u64; 3]> {
    let (zip64, _) = find_extra(extra, ZIP64_EXTRA_ID)
        .unwrap_or_default()
        .as_chunks();
    let mut zip64 = zip64.iter().copied().map(u64::from_le_bytes);
    let mut wide = [0; 3];
    for (wide, narrow) in wide.iter_mut().zip(narrow) {
        *wide = match narrow {
            u32::MAX => zip64.next()?,
            _ => narrow.into(),
        };
    }
    Some(wide)
}

fn find_extra(mut extra: &[u8], id: u16) -> Option<&[u8]> {
    while extra.len() >= 4 {
        let field_id = read_u16(extra, 0)?;
        let len = read_u16(extra, 2)? as usize;
        if field_id == id {
            return extra.get(4..4 + len);
        }
        extra = extra.get(4 + len..)?;
    }
    None
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    read_array(bytes, at).map(u16::from_le_bytes)
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    read_array(bytes, at).map(u32::from_le_bytes)
}

fn read_u64(bytes: &[u8], at: usize) -> Option<u64> {
    read_array(bytes, at).map(u64::from_le_bytes)
}

fn read_array<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..)?.first_chunk().copied()
}

const WINDOW_LEN: u64 = 32 * 1024;

const RAW_DEFLATE: c_int = -15;
const BLOCK_END: c_int = 128;
const LAST_BLOCK: c_int = 64;
const UNUSED_BITS: c_int = 7;

struct Inflater(Box<z_stream>);

struct Step {
    consumed: usize,
    produced: usize,
    finished: bool,
    boundary: Option<u8>,
}

impl Inflater {
    fn new() -> Self {
        let mut stream = Box::new(z_stream::default());
        // SAFETY: the stream is zeroed as `inflateInit2_` expects.
        let code = unsafe {
            inflateInit2_(
                &mut *stream,
                RAW_DEFLATE,
                zlibVersion(),
                size_of::<z_stream>() as c_int,
            )
        };
        assert_eq!(code, Z_OK, "creating an inflater failed");
        Self(stream)
    }

    /// Continues a stream from a boundary.
    fn resume(unused_bits: u8, last_byte: u8, window: &[u8]) -> Option<Self> {
        let mut inflater = Self::new();
        let stream = &mut *inflater.0;
        let bits = c_int::from(unused_bits);
        let prime = c_int::from(last_byte) >> (8 - bits);
        // SAFETY: the stream is initialized and `window` is valid for its length.
        unsafe {
            if bits > 0 && inflatePrime(stream, bits, prime) != Z_OK {
                return None;
            }
            let window_len = window.len() as u32;
            if !window.is_empty()
                && inflateSetDictionary(stream, window.as_ptr(), window_len) != Z_OK
            {
                return None;
            }
        }
        Some(inflater)
    }

    fn inflate(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop_at_blocks: bool,
    ) -> io::Result<Step> {
        let stream = &mut *self.0;
        stream.next_in = input.as_ptr();
        stream.avail_in = u32::try_from(input.len()).unwrap_or(u32::MAX);
        stream.next_out = output.as_mut_ptr();
        stream.avail_out = u32::try_from(output.len()).unwrap_or(u32::MAX);
        let (available_in, available_out) = (stream.avail_in, stream.avail_out);
        let flush = if stop_at_blocks { Z_BLOCK } else { Z_NO_FLUSH };

        // SAFETY: the stream is initialized and its buffers are valid for the
        // lengths set above.
        let code = unsafe { inflate(stream, flush) };
        if !matches!(code, Z_OK | Z_STREAM_END | Z_BUF_ERROR) {
            return Err(corrupt("the zip has an invalid deflate stream"));
        }

        let at_boundary = stream.data_type & BLOCK_END != 0 && stream.data_type & LAST_BLOCK == 0;
        Ok(Step {
            consumed: (available_in - stream.avail_in) as usize,
            produced: (available_out - stream.avail_out) as usize,
            finished: code == Z_STREAM_END,
            boundary: at_boundary.then_some((stream.data_type & UNUSED_BITS) as u8),
        })
    }
}

impl Drop for Inflater {
    fn drop(&mut self) {
        // SAFETY: the stream is initialized.
        unsafe { inflateEnd(&mut *self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::{
        Installer, Operation,
        testing::{
            Install, Remote, Tree, check_extracts, check_extracts_with_links, check_fails,
            check_resumes, check_resumes_with_links, extracted_size, inspect, lose_a_page,
            made_links, mixed_data, tree,
        },
    };
    use ::zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
    use config::paths::DOWNLOAD_STATE_DIR;
    use std::fs;

    const RESUME_SLACK: u64 = 96 * 1024 + METADATA_LEN;
    const METADATA_LEN: u64 = crate::install::SNIFF_LEN + TAIL_LEN;

    type Writer = ZipWriter<io::Cursor<Vec<u8>>>;

    fn stored() -> SimpleFileOptions {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    }

    fn deflated() -> SimpleFileOptions {
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
    }

    fn build(add_entries: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut writer = ZipWriter::new(io::Cursor::new(Vec::new()));
        add_entries(&mut writer);
        writer.finish().unwrap().into_inner()
    }

    fn add(writer: &mut Writer, name: &str, options: SimpleFileOptions, data: &[u8]) {
        writer.start_file(name, options).unwrap();
        writer.write_all(data).unwrap();
    }

    /// Replaces every `from` with the raw bytes `to`.
    fn rename(file: &mut [u8], from: &str, to: &[u8]) {
        let from = from.as_bytes();
        while let Some(at) = file.windows(from.len()).position(|bytes| bytes == from) {
            file[at..][..to.len()].copy_from_slice(to);
        }
    }

    /// Overwrites the bytes at `at` in the first entry of the directory.
    fn patch_directory(file: &mut [u8], at: usize, bytes: &[u8]) {
        patch_entry(file, 0, at, bytes);
    }

    /// Overwrites the bytes at `at` in the `index`th entry of the directory.
    fn patch_entry(file: &mut [u8], index: usize, at: usize, bytes: &[u8]) {
        let signature = DIRECTORY_ENTRY_SIGNATURE.to_le_bytes();
        let (entry, _) = file
            .windows(4)
            .enumerate()
            .filter(|(_, bytes)| *bytes == signature)
            .nth(index)
            .unwrap();
        file[entry + at..][..bytes.len()].copy_from_slice(bytes);
    }

    fn game() -> (Vec<u8>, Tree) {
        let files = [
            ("game.exe", deflated(), mixed_data(700_000)),
            ("data/level1.pak", stored(), mixed_data(150_000)),
            ("data/level2.pak", deflated(), mixed_data(300_000)),
            ("data/empty.txt", stored(), Vec::new()),
            ("readme.txt", deflated(), b"hello".to_vec()),
        ];
        let file = build(|writer| {
            for (name, options, data) in &files {
                add(writer, name, *options, data);
            }
            writer.add_directory("saves/", stored()).unwrap();
        });
        let mut tree: Tree = files
            .into_iter()
            .map(|(name, _, data)| (name.to_string(), data))
            .collect();
        tree.insert("saves/".to_string(), Vec::new());
        (file, tree)
    }

    #[test]
    fn extracts_stored_and_deflated_files_and_dirs() {
        let (file, tree) = game();
        check_extracts(&file, &tree);
    }

    #[test]
    fn extracts_streamed_zips() {
        let data = mixed_data(200_000);
        let mut writer = ZipWriter::new_stream(Vec::new());
        for (name, options) in [("a.bin", deflated()), ("b.bin", stored())] {
            writer.start_file(name, options).unwrap();
            writer.write_all(&data).unwrap();
        }
        let file = writer.finish().unwrap().into_inner();

        check_extracts(&file, &tree(&[("a.bin", &data), ("b.bin", &data)]));
    }

    #[test]
    fn extracts_zip64_entries() {
        let data = mixed_data(100_000);
        let file = build(|writer| {
            add(writer, "a.bin", deflated().large_file(true), &data);
            add(writer, "b.bin", stored().large_file(true), &data);
        });
        check_extracts(&file, &tree(&[("a.bin", &data), ("b.bin", &data)]));
    }

    #[test]
    fn extracts_zips_with_backslash_separators() {
        let file = build(|writer| {
            writer.add_directory("data\\", stored()).unwrap();
            add(writer, "data\\level1.pak", deflated(), b"level");
            writer.add_directory("saves\\", stored()).unwrap();
        });
        check_extracts(
            &file,
            &tree(&[("data/level1.pak", "level"), ("saves/", "")]),
        );
    }

    #[track_caller]
    fn check_keeps_the_last(first: &str, last: &str) {
        let mut file = build(|writer| {
            add(writer, first, deflated(), &mixed_data(700_000));
            add(writer, "game.new", stored(), b"patched");
        });
        rename(&mut file, "game.new", last.as_bytes());

        let install = Install::extracted(&file);

        let extracted = fs::read(install.path().join(last)).unwrap();
        assert!(extracted == b"patched", "{first} then {last}");
    }

    // Handled by `Output` for every format, but zips are the easiest
    // way to reproduce it.
    #[test]
    fn keeps_the_last_of_entries_with_the_same_name() {
        check_keeps_the_last("game.exe", "game.exe");
        check_keeps_the_last("game.exe", "GAME.EXE");
    }

    #[test]
    fn extracts_more_empty_files_than_it_can_have_open() {
        let names: Vec<_> = (0..100).map(|i| format!("empty{i}.txt")).collect();
        let file = build(|writer| {
            for name in &names {
                add(writer, name, stored(), b"");
            }
        });
        let files: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
        check_extracts(&file, &tree(&files));
    }

    #[test]
    fn decodes_unflagged_names_as_cp437() {
        let mut file = build(|writer| {
            add(writer, "caf\u{1}.txt", stored(), b"one");
            add(writer, "caf\u{2}.txt", stored(), b"two");
        });
        rename(&mut file, "caf\u{1}.txt", b"caf\x82.txt");
        rename(&mut file, "caf\u{2}.txt", b"caf\x8A.txt");

        check_extracts(&file, &tree(&[("café.txt", "one"), ("cafè.txt", "two")]));
    }

    /// `鳥01.ogg` in Shift-JIS.
    const SHIFT_JIS_NAME: &[u8] = b"\x92\xB901.ogg";

    #[track_caller]
    fn check_unicode_path(written_for: &[u8], expected: &str) {
        let mut field = vec![UNICODE_PATH_VERSION];
        field.extend(crc32fast::hash(written_for).to_le_bytes());
        field.extend("鳥01.ogg".as_bytes());
        let mut options = stored().into_full_options();
        options
            .add_extra_field(UNICODE_PATH_EXTRA_ID, field, true)
            .unwrap();
        let placeholder = "\u{1}".repeat(SHIFT_JIS_NAME.len());
        let mut file = build(|writer| {
            writer.start_file(&*placeholder, options).unwrap();
            writer.write_all(b"data").unwrap();
        });
        rename(&mut file, &placeholder, SHIFT_JIS_NAME);

        check_extracts(&file, &tree(&[(expected, "data")]));
    }

    #[test]
    fn uses_the_unicode_path_written_for_the_name() {
        check_unicode_path(SHIFT_JIS_NAME, "鳥01.ogg");
    }

    #[test]
    fn ignores_a_unicode_path_written_for_another_name() {
        check_unicode_path(b"renamed.ogg", "Æ╣01.ogg");
    }

    fn symlink(writer: &mut Writer, name: &str, target: &str) {
        writer.add_symlink(name, target, stored()).unwrap();
    }

    #[test]
    fn creates_symlinks_made_on_macos() {
        let mut file = build(|writer| {
            symlink(writer, "link", "a.txt");
            add(writer, "a.txt", stored(), b"a");
        });
        patch_directory(&mut file, 5, &[HOST_MACOS]);

        check_extracts_with_links(&file, &tree(&[("a.txt", "a")]), &[("link", "a.txt")]);
    }

    const FRAMEWORK: &str = "Game.app/Contents/Frameworks/Electron Framework.framework";

    fn framework() -> (Vec<u8>, Tree, [(String, &'static str); 3]) {
        let links = [
            ("Electron Framework", "Versions/Current/Electron Framework"),
            ("Resources", "Versions/Current/Resources"),
            ("Versions/Current", "A"),
        ]
        .map(|(name, target)| (format!("{FRAMEWORK}/{name}"), target));
        let files = [
            ("Versions/A/Electron Framework", mixed_data(50_000)),
            ("Versions/A/Resources/Info.plist", b"plist".to_vec()),
        ]
        .map(|(name, data)| (format!("{FRAMEWORK}/{name}"), data));

        let file = build(|writer| {
            for (name, target) in &links {
                symlink(writer, name, target);
            }
            for (name, data) in &files {
                add(writer, name, deflated(), data);
            }
        });
        (file, files.into_iter().collect(), links)
    }

    fn as_pairs<'a>(links: &'a [(String, &'static str)]) -> Vec<(&'a str, &'a str)> {
        links
            .iter()
            .map(|(name, target)| (name.as_str(), *target))
            .collect()
    }

    #[test]
    fn creates_framework_symlinks_wherever_they_are_in_the_zip() {
        let (file, tree, links) = framework();

        let install = check_extracts_with_links(&file, &tree, &as_pairs(&links));

        if cfg!(unix) {
            let read = |name: &str| fs::read(install.path().join(FRAMEWORK).join(name)).unwrap();
            assert_eq!(
                read("Electron Framework"),
                tree[&format!("{FRAMEWORK}/Versions/A/Electron Framework")]
            );
            assert_eq!(read("Resources/Info.plist"), b"plist");
        }
    }

    #[test]
    fn refuses_symlinks_that_could_point_outside() {
        let file = build(|writer| {
            for (name, target) in [
                ("up", ".."),
                ("up2", "../outside"),
                ("inner", "a/../a.txt"),
                ("x/y/b", "../.."),
                ("x/y/a", "b/.."),
                ("absolute", "/etc/passwd"),
                ("backslashes", "..\\outside"),
                ("state", ".thrustr/state.json"),
                ("scratch", "sub/.TDownload"),
                ("empty", ""),
                ("nul", "a\0b"),
                ("kept", "a.txt"),
            ] {
                symlink(writer, name, target);
            }
            add(writer, "a.txt", stored(), b"a");
        });

        check_extracts_with_links(&file, &tree(&[("a.txt", "a")]), &[("kept", "a.txt")]);
    }

    #[test]
    fn never_writes_files_through_symlinks() {
        let file = build(|writer| {
            symlink(writer, "here", ".");
            add(writer, "here/.thrustr/state.json", stored(), b"state");
            symlink(writer, "alias", "real");
            add(writer, "alias/file", stored(), b"alias");
            add(writer, "real/file", stored(), b"real");
        });

        let expected = tree(&[
            ("here/.thrustr/state.json", "state"),
            ("alias/file", "alias"),
            ("real/file", "real"),
        ]);
        let install = check_extracts_with_links(&file, &expected, &[]);
        assert!(!install.path().join(DOWNLOAD_STATE_DIR).exists());
    }

    #[test]
    fn creates_deflated_symlinks() {
        let mut file = build(|writer| {
            add(writer, "link", deflated(), b"a.txt");
            add(writer, "a.txt", stored(), b"a");
        });
        patch_directory(&mut file, 5, &[HOST_UNIX]);
        patch_directory(&mut file, 40, &0o120_777u16.to_le_bytes());

        check_extracts_with_links(&file, &tree(&[("a.txt", "a")]), &[("link", "a.txt")]);
    }

    #[test]
    fn skips_symlinks_with_too_long_targets() {
        let longest = "a".repeat(MAX_LINK_TARGET_LEN as usize);
        let too_long = "a".repeat(MAX_LINK_TARGET_LEN as usize + 1);
        let file = build(|writer| {
            symlink(writer, "longest", &longest);
            symlink(writer, "too_long", &too_long);
        });

        check_extracts_with_links(&file, &Tree::new(), &[("longest", longest.as_str())]);
    }

    #[test]
    fn refuses_zips_with_too_many_symlinks() {
        let target = "a".repeat(1000);
        let file = build(|writer| {
            for i in 0..1100 {
                symlink(writer, &format!("link{i}"), &target);
            }
        });

        check_fails(&file, io::ErrorKind::Unsupported);
    }

    #[test]
    fn fails_on_a_corrupt_symlink() {
        let target = b"a-target-name";
        let mut file = build(|writer| symlink(writer, "link", str::from_utf8(target).unwrap()));
        let at = file
            .windows(target.len())
            .position(|bytes| bytes == target)
            .unwrap();
        file[at] ^= 1;

        check_fails(&file, io::ErrorKind::InvalidData);
    }

    #[test]
    fn resumes_with_the_symlinks_seen_before_stopping() {
        let (big, other) = (mixed_data(200_000), mixed_data(100_000));
        let file = build(|writer| {
            add(writer, "big.bin", deflated(), &big);
            symlink(writer, "big.link", "big.bin");
            add(writer, "other.bin", stored(), &other);
            symlink(writer, "dir/link", "x");
            add(writer, "last.bin", deflated(), &big);
        });
        let expected = tree(&[("big.bin", &big), ("other.bin", &other), ("last.bin", &big)]);
        let links = [("big.link", "big.bin"), ("dir/link", "x")];

        check_resumes_with_links(&file, &expected, &links, 7919, RESUME_SLACK);
    }

    #[test]
    fn stopping_while_making_symlinks_only_makes_them_again() {
        let (file, tree, links) = framework();
        let install = Install::extracted(&file);
        let targets: serde_json::Map<_, _> = links
            .iter()
            .map(|(name, target)| (name.clone(), (*target).into()))
            .collect();
        install.edit_state(|saved| {
            saved["format"] = "links".into();
            saved["state"] = serde_json::json!({ "extracted": saved["state"], "links": targets });
        });
        #[cfg(unix)]
        {
            let link = |name: &str| install.path().join(FRAMEWORK).join(name);
            fs::remove_file(link("Resources")).unwrap();
            fs::remove_file(link("Versions/Current")).unwrap();
            std::os::unix::fs::symlink("elsewhere", link("Versions/Current")).unwrap();
        }

        let (result, fed) = install.extract(&file, "v1", u64::MAX);

        result.unwrap();
        assert_eq!(fed, 0);
        assert_eq!(install.tree(), tree);
        assert_eq!(install.links(), made_links(&as_pairs(&links)));
    }

    #[test]
    fn skips_finder_metadata() {
        let file = build(|writer| {
            add(writer, "Game.app/Icon\r", stored(), b"");
            add(writer, "__MACOSX/Game.app/._Icon\r", deflated(), b"fork");
            add(writer, "Game.app/game", deflated(), b"binary");
        });
        check_extracts(&file, &tree(&[("Game.app/game", "binary")]));
    }

    #[test]
    fn skips_entries_it_must_not_write() {
        let file = build(|writer| {
            for name in [
                "../outside.txt",
                "a/../../outside.txt",
                ".thrustr/state.json",
                ".Thrustr/other",
                ".TDownload/0123456789abcdef.state",
                "/rooted.txt",
                "inside/./file.txt",
            ] {
                add(writer, name, stored(), b"data");
            }
            writer
                .add_symlink("link", "inside/file.txt", stored())
                .unwrap();
        });

        let expected = [("rooted.txt", "data"), ("inside/file.txt", "data")];
        check_extracts_with_links(&file, &tree(&expected), &[("link", "inside/file.txt")]);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_executable_bits() {
        use std::os::unix::fs::PermissionsExt;
        let file = build(|writer| {
            add(writer, "game.sh", stored().unix_permissions(0o755), b"#!");
            add(
                writer,
                "data.pak",
                stored().unix_permissions(0o644),
                b"data",
            );
            add(writer, "empty.sh", stored().unix_permissions(0o755), b"");
        });

        let install = Install::extracted(&file);

        for (name, executable) in [("game.sh", true), ("data.pak", false), ("empty.sh", true)] {
            let mode = fs::metadata(install.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111 == 0o111, executable, "{name}");
        }
    }

    #[test]
    fn resumes_where_it_stopped() {
        let (file, tree) = game();
        check_resumes(&file, &tree, 7919, RESUME_SLACK);
    }

    #[test]
    fn resumes_after_many_stops() {
        let (file, tree) = game();
        let install = Install::new();
        let mut runs = 0;
        while install.extract(&file, "v1", 500_000).0.is_err() {
            runs += 1;
            assert!(runs < 100, "it doesn't make progress");
        }

        assert_eq!(install.tree(), tree);
    }

    #[test]
    fn resumes_a_stored_entry_stopped_at_its_last_byte() {
        let data = mixed_data(500_000);
        let file = build(|writer| {
            add(writer, "a.bin", stored(), &data);
            add(writer, "b.bin", stored(), b"b");
        });
        let data_start = file.windows(16).position(|w| w == &data[..16]).unwrap();
        let install = Install::extracted(&file);
        install.edit_state(|saved| {
            saved["format"] = "zip".into();
            saved["state"] = serde_json::json!({
                "done": 0,
                "partial": {
                    "data_start": data_start, "consumed": data.len(), "written": data.len(),
                    "crc32": crc32fast::hash(&data), "unused_bits": 0, "last_byte": 0,
                },
                "links": {},
            });
        });

        let (result, fed) = install.extract(&file, "v1", u64::MAX);

        result.unwrap();
        assert!(fed < data.len() as u64, "{fed} bytes downloaded again");
        assert_eq!(
            install.tree(),
            tree(&[("a.bin", &data[..]), ("b.bin", b"b")])
        );
    }

    #[test]
    fn starts_an_entry_over_if_its_file_is_gone() {
        let (file, tree) = game();
        let install = Install::new();
        install.extract(&file, "v1", 600_000).0.unwrap_err();
        fs::remove_file(install.path().join("game.exe")).unwrap();

        install.extract(&file, "v1", u64::MAX).0.unwrap();

        assert_eq!(install.tree(), tree);
    }

    #[test]
    fn starts_an_entry_over_if_its_file_is_corrupt() {
        let (file, tree) = game();
        let install = Install::new();
        install.extract(&file, "v1", 600_000).0.unwrap_err();
        lose_a_page(&install.path().join("game.exe"));

        install.extract(&file, "v1", u64::MAX).0.unwrap();

        assert_eq!(install.tree(), tree);
    }

    #[test]
    fn fails_on_corrupt_data() {
        let data = mixed_data(100_000);
        for options in [stored(), deflated()] {
            let mut file = build(|writer| add(writer, "a.bin", options, &data));
            file[20_000] ^= 1;
            check_fails(&file, io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn fails_on_a_non_empty_entry_without_data() {
        let mut file = build(|writer| add(writer, "a.bin", deflated(), b"hello hello"));
        patch_directory(&mut file, 20, &[0; 4]);

        check_fails(&file, io::ErrorKind::InvalidData);
    }

    #[test]
    fn stops_an_entry_inflating_past_its_size() {
        let mut file = build(|writer| add(writer, "bomb.bin", deflated(), &vec![0; 20_000_000]));
        patch_directory(&mut file, 24, &1_000u32.to_le_bytes());
        let install = Install::new();

        let (result, _) = install.extract(&file, "v1", u64::MAX);

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let written = fs::metadata(install.path().join("bomb.bin")).unwrap().len();
        assert!(written <= 1_000, "{written} bytes written");
    }

    #[test]
    fn errors_name_the_entry_that_failed() {
        let file = build(|writer| {
            add(writer, "data", stored(), b"a file");
            add(writer, "data/level1.pak", stored(), b"level");
        });

        let (result, _) = Install::new().extract(&file, "v1", u64::MAX);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("data"), "{error}");
    }

    #[test]
    fn fails_before_downloading_a_zip_it_cannot_extract() {
        let data = mixed_data(500_000);
        let zip = build(|writer| add(writer, "a.bin", stored(), &data));
        let smaller = (data.len() as u32 - 1).to_le_bytes();
        for (entry, at, bytes) in [
            ("compressed with an unknown method", 10, &[99][..]),
            ("encrypted", 8, &[FLAG_ENCRYPTED as u8]),
            ("stored with a different size", 20, &smaller),
        ] {
            let mut file = zip.clone();
            patch_directory(&mut file, at, bytes);

            let (result, fed) = Install::new().extract(&file, "v1", u64::MAX);

            let error = result.expect_err(entry);
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{entry}: {error}");
            assert!(fed <= METADATA_LEN, "{entry}: {fed} bytes downloaded");
        }
    }

    #[test]
    fn refuses_zips_whose_entries_overlap() {
        let data = mixed_data(1000);
        let mut file = build(|writer| {
            add(writer, "a.bin", stored(), &data);
            add(writer, "b.bin", stored(), &data);
        });
        patch_entry(&mut file, 1, 42, &0u32.to_le_bytes());

        check_fails(&file, io::ErrorKind::Unsupported);
    }

    const DATA_LEN: usize = 1000;

    fn listing(sizes: &[u64]) -> ListingBuilder {
        ListingBuilder {
            sizes: sizes.to_vec(),
            zip64: false,
            real_end: false,
            comment: Vec::new(),
        }
    }

    struct ListingBuilder {
        sizes: Vec<u64>,
        zip64: bool,
        /// Keeps the real values in the end record instead of the maxed ones.
        real_end: bool,
        comment: Vec<u8>,
    }

    impl ListingBuilder {
        fn zip64(mut self) -> Self {
            self.zip64 = true;
            self
        }

        fn zip64_with_real_end(mut self) -> Self {
            self.zip64 = true;
            self.real_end = true;
            self
        }

        fn comment(mut self, comment: &[u8]) -> Self {
            self.comment = comment.to_vec();
            self
        }

        fn build(self) -> Vec<u8> {
            let mut out = vec![0; DATA_LEN];
            out[..4].copy_from_slice(&LOCAL_HEADER_SIGNATURE.to_le_bytes());

            for (index, &size) in self.sizes.iter().enumerate() {
                let name = format!("file{index}");
                let mut extra = Vec::new();
                // An unrelated field to skip.
                extra.extend(0x5455u16.to_le_bytes());
                extra.extend(5u16.to_le_bytes());
                extra.extend([0; 5]);
                let narrow = u32::try_from(size).ok().filter(|&size| size != u32::MAX);
                if narrow.is_none() {
                    extra.extend(ZIP64_EXTRA_ID.to_le_bytes());
                    extra.extend(16u16.to_le_bytes());
                    extra.extend(size.to_le_bytes());
                    extra.extend(size.to_le_bytes());
                }

                out.extend(DIRECTORY_ENTRY_SIGNATURE.to_le_bytes());
                out.extend([0; 16]);
                out.extend(narrow.unwrap_or(u32::MAX).to_le_bytes());
                out.extend(narrow.unwrap_or(u32::MAX).to_le_bytes());
                out.extend((name.len() as u16).to_le_bytes());
                out.extend((extra.len() as u16).to_le_bytes());
                out.extend([0; 14]);
                out.extend(name.as_bytes());
                out.extend(extra);
            }

            let directory_len = (out.len() - DATA_LEN) as u64;
            let entries = self.sizes.len() as u64;

            if self.zip64 {
                let zip64_end = out.len() as u64;
                out.extend(ZIP64_DIRECTORY_END_SIGNATURE.to_le_bytes());
                out.extend(44u64.to_le_bytes());
                out.extend([0; 12]);
                out.extend(entries.to_le_bytes());
                out.extend(entries.to_le_bytes());
                out.extend(directory_len.to_le_bytes());
                out.extend((DATA_LEN as u64).to_le_bytes());

                out.extend(ZIP64_LOCATOR_SIGNATURE.to_le_bytes());
                out.extend(0u32.to_le_bytes());
                out.extend(zip64_end.to_le_bytes());
                out.extend(1u32.to_le_bytes());
            }

            let (entries, directory_len, offset) = if self.zip64 && !self.real_end {
                (u16::MAX, u32::MAX, u32::MAX)
            } else {
                (entries as u16, directory_len as u32, DATA_LEN as u32)
            };
            out.extend(DIRECTORY_END_SIGNATURE.to_le_bytes());
            out.extend([0; 4]);
            out.extend(entries.to_le_bytes());
            out.extend(entries.to_le_bytes());
            out.extend(directory_len.to_le_bytes());
            out.extend(offset.to_le_bytes());
            out.extend((self.comment.len() as u16).to_le_bytes());
            out.extend(self.comment);

            out
        }
    }

    #[test]
    fn measures_the_extracted_size() {
        assert_eq!(extracted_size(&listing(&[10, 20, 30]).build()), Some(60));
        assert_eq!(extracted_size(&listing(&[]).build()), Some(0));
    }

    #[test]
    fn measures_zip64_sizes() {
        let huge = 5 * 1024 * 1024 * 1024;
        let file = listing(&[huge, 7]).zip64().build();
        assert_eq!(extracted_size(&file), Some(huge + 7));
    }

    #[test]
    fn finds_the_directory_past_a_comment() {
        let comment = b"PK\x05\x06 looks like the directory's end, but isn't";
        let file = listing(&[10, 20]).comment(comment).build();
        assert_eq!(extracted_size(&file), Some(30));
    }

    #[test]
    fn finds_the_zip64_directory_even_when_the_end_record_has_real_values() {
        let file = listing(&[10, 20]).zip64_with_real_end().build();
        assert_eq!(extracted_size(&file), Some(30));
    }

    #[test]
    fn fetches_a_large_directory_separately() {
        let sizes = vec![1; TAIL_LEN as usize / 32];
        for zip in [listing(&sizes), listing(&sizes).zip64()] {
            let file = zip.build();
            let remote = Remote::new(&file, u64::MAX);
            let installer = Installer::inspect(&remote.source("v1"), Operation::Extract);
            remote.serve(&installer).unwrap();

            let size = installer.info().unwrap().extracted_size;
            assert_eq!(size, Some(sizes.len() as u64));
            assert_eq!(remote.requests().len(), 3);
            assert!(remote.fed() <= file.len() as u64);
        }
    }

    #[test]
    fn fails_on_a_zip_without_a_valid_directory() {
        let mut file = listing(&[10, 20]).build();
        file[DATA_LEN] = 0;
        assert_eq!(
            inspect(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
