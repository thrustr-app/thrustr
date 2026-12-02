use super::{
    ArchiveInfo, Extracted, Format, MAX_DECODER_MEMORY, corrupt, encrypted, entry_error,
    input::Input,
    is_retryable,
    layout::{EntryKind, Layout},
    output::{Checkpoints, Links, MAX_LINK_TARGET_LEN, Output, warn_skipped_link},
    unsupported,
};
use serde::{Deserialize, Serialize};
use sevenz_turbo::{
    Archive, ArchiveEntry, ArchiveLimits, ArchiveReader, Block, Coder, EncoderMethod, EntryRead,
    Error, Lzma2Handle, Password,
};
use std::{
    convert::Infallible,
    io,
    ops::Range,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::Duration,
};
use tracing::warn;

pub static FORMAT: Format = Format {
    extensions: &[".7z"],
    sniff: |head| head.starts_with(b"7z\xBC\xAF\x27\x1C"),
    open: |input| Ok(Box::new(open(input)?)),
};

const FILE_TYPE_MASK: u32 = 0o170_000;
const SYMLINK: u32 = 0o120_000;
const GOVERN_INTERVAL: Duration = Duration::from_millis(50);
const DECODABLE_METHODS: &[&[u8]] = &[
    EncoderMethod::ID_COPY,
    EncoderMethod::ID_DELTA,
    EncoderMethod::ID_LZMA,
    EncoderMethod::ID_LZMA2,
    EncoderMethod::ID_PPMD,
    EncoderMethod::ID_BZIP2,
    EncoderMethod::ID_BCJ2,
    EncoderMethod::ID_BCJ_X86,
    EncoderMethod::ID_BCJ_PPC,
    EncoderMethod::ID_BCJ_IA64,
    EncoderMethod::ID_BCJ_ARM,
    EncoderMethod::ID_BCJ_ARM64,
    EncoderMethod::ID_BCJ_ARM_THUMB,
    EncoderMethod::ID_BCJ_SPARC,
    EncoderMethod::ID_BCJ_RISCV,
];

impl super::Archive for Archive {
    fn info(&self) -> ArchiveInfo {
        ArchiveInfo::from_sizes(self.files.iter().map(|file| file.size))
    }

    fn extract(
        self: Box<Self>,
        input: &mut Input,
        output: &mut Output,
        checkpoints: &mut Checkpoints,
    ) -> io::Result<Extracted> {
        extract(*self, input, output, checkpoints)
    }
}

fn extract(
    archive: Archive,
    input: &mut Input,
    output: &mut Output,
    checkpoints: &mut Checkpoints,
) -> io::Result<Extracted> {
    checkpoints.set_format("7z");
    let layout = Layout::new(
        archive
            .files
            .iter()
            .filter_map(|entry| Some((entry.name.as_str(), entry_kind(entry)?))),
    );
    let last_block = archive.blocks.len().checked_sub(1);
    input.set_limit(last_block.map(|block| packed_range(&archive, block).end));

    let State { done, mut links }: State = checkpoints.load().unwrap_or_default();
    for file in archive.files.iter().filter(|file| !file.has_stream) {
        write_entry(output, &layout, &mut links, file, &mut &[][..]).map_err(io_error)?;
    }

    let cores = thread::available_parallelism().map_or(1, |cores| cores.get() as u32);
    let limits = ArchiveLimits::memory(MAX_DECODER_MEMORY);
    let mut reader =
        ArchiveReader::from_archive_with_limits(archive, input.clone(), Password::empty(), limits)
            .map_err(io_error)?
            .with_adaptive_lzma2();

    with_lzma2_governor(reader.lzma2_handle(), cores, || -> io::Result<()> {
        for block in done..reader.archive().blocks.len() {
            let Range { start, end } = packed_range(reader.archive(), block);
            let threads = decoder_threads(&reader.archive().blocks[block], cores);
            input.progress_to(start);
            // The spool only helps if a retry restarts at this block.
            if input.begin_unit(start, end - start)? {
                checkpoints.save(&State {
                    done: block,
                    links: &links,
                })?;
            }

            let decoded = reader
                .block_decoder(block)
                .and_then(|decoder| {
                    decoder
                        .with_threads(threads)
                        .for_each_entries_direct(&mut |entry, data| {
                            write_entry(output, &layout, &mut links, entry, data)?;
                            Ok(true)
                        })
                })
                .map_err(io_error);
            if !decoded.as_ref().is_err_and(is_retryable) {
                input.end_unit()?;
            }
            decoded?;

            if checkpoints.is_due() {
                checkpoints.save(&State {
                    done: block + 1,
                    links: &links,
                })?;
            }
        }
        Ok(())
    })?;

    Ok(Extracted {
        links,
        lone_file: layout.into_lone_file(),
    })
}

#[derive(Serialize, Deserialize, Default)]
struct State<L = Links> {
    done: usize,
    links: L,
}

fn open(input: &mut Input) -> io::Result<Archive> {
    let archive = read_archive(input)?;
    let undecodable = archive
        .blocks
        .iter()
        .flat_map(|block| &block.coders)
        .map(Coder::encoder_method_id)
        .find(|method| !DECODABLE_METHODS.contains(method));
    if let Some(method) = undecodable {
        let name = EncoderMethod::by_id(method)
            .map_or_else(|| format!("{method:?}"), |method| method.name().into());
        return Err(io_error(Error::UnsupportedCompressionMethod(name)));
    }
    let memory = archive
        .decoder_memory(&ArchiveLimits::memory(MAX_DECODER_MEMORY), 1)
        .map_err(|coder| io_error(Error::UnsupportedCompressionMethod(coder.to_string())))?;
    if memory.resident_bytes > MAX_DECODER_MEMORY {
        return Err(unsupported(format!(
            "extracting the archive needs {} bytes of memory, more than the {MAX_DECODER_MEMORY} allowed",
            memory.resident_bytes
        )));
    }
    Ok(archive)
}

/// Reads the index at the end without it counting as progress.
fn read_archive(input: &mut Input) -> io::Result<Archive> {
    input.set_quiet(true);
    let archive = Archive::read(input, &Password::empty());
    input.set_quiet(false);
    archive.map_err(io_error)
}

fn packed_range(archive: &Archive, block: usize) -> Range<u64> {
    let streams = archive.block_pack_streams(block);
    let start = streams.first().map_or(0, |stream| stream.offset);
    let end = streams
        .last()
        .map_or(start, |stream| stream.offset + stream.size);
    start..end
}

fn decoder_threads(block: &Block, cores: u32) -> u32 {
    let lzma2 = block
        .coders
        .iter()
        .any(|coder| coder.encoder_method_id() == EncoderMethod::ID_LZMA2);
    // LZMA2 starts on one thread and the governor adds more as needed.
    if lzma2 { 1 } else { cores }
}

fn with_lzma2_governor<T>(lzma2: Lzma2Handle, cores: u32, decode: impl FnOnce() -> T) -> T {
    if cores == 1 {
        return decode();
    }

    thread::scope(|scope| {
        let (stop, interrupted) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("install-lzma2".into())
            .spawn_scoped(scope, move || govern_lzma2(&lzma2, cores, &interrupted));
        if let Err(error) = spawned {
            warn!("LZMA2 will decode on one thread: {error}");
        }
        let decoded = decode();
        drop(stop);
        decoded
    })
}

fn govern_lzma2(lzma2: &Lzma2Handle, cores: u32, interrupted: &Receiver<Infallible>) {
    while let Err(RecvTimeoutError::Timeout) = interrupted.recv_timeout(GOVERN_INTERVAL) {
        let Some(progress) = lzma2.progress() else {
            continue;
        };
        let threads = lzma2_threads(progress.pending_runs, cores);
        if threads != progress.threads {
            lzma2.set_threads(threads);
        }
    }
}

fn lzma2_threads(pending_runs: usize, cores: u32) -> u32 {
    u32::try_from(pending_runs)
        .unwrap_or(u32::MAX)
        .saturating_add(1)
        .min(cores)
}

fn entry_kind(entry: &ArchiveEntry) -> Option<EntryKind> {
    let unix_symlink = entry
        .unix_mode()
        .is_some_and(|mode| mode & FILE_TYPE_MASK == SYMLINK);
    if entry.is_anti_item || (entry.is_symlink() && !unix_symlink) {
        None
    } else if unix_symlink {
        Some(EntryKind::Symlink)
    } else if entry.is_directory {
        Some(EntryKind::Dir)
    } else {
        Some(EntryKind::File)
    }
}

fn write_entry(
    output: &mut Output,
    layout: &Layout,
    links: &mut Links,
    entry: &ArchiveEntry,
    data: &mut dyn EntryRead,
) -> Result<(), Error> {
    let Some((kind, path)) = entry_kind(entry).zip(layout.resolve(&entry.name)) else {
        return Ok(());
    };
    let entry_error = entry_error(&entry.name);
    match kind {
        EntryKind::Symlink => {
            if entry.size > MAX_LINK_TARGET_LEN {
                warn_skipped_link(&entry.name, "its target is too long");
                return Ok(());
            }
            let mut target = Vec::with_capacity(entry.size as usize);
            data.write_rest(&mut target)?;
            links
                .add(&entry.name, path, &target)
                .map_err(&entry_error)?;
        }
        EntryKind::Dir => output.create_dir(&path).map_err(&entry_error)?,
        EntryKind::File => {
            let executable = entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0);
            let mut file = output.create(&path, executable).map_err(&entry_error)?;
            data.write_rest(&mut file)?;
            file.finish()?;
        }
    }
    Ok(())
}

fn io_error(error: Error) -> io::Error {
    if let Some(cause) = error.io_error() {
        return io::Error::new(cause.kind(), cause.to_string());
    }
    let cause = match &error {
        Error::BlockDecode { cause, .. } => cause,
        error => error,
    };
    match cause {
        // Fails as an unknown method because `sevenz_turbo` is built without AES.
        Error::UnsupportedCompressionMethod(method)
            if method == EncoderMethod::AES256_SHA256.name() =>
        {
            encrypted()
        }
        Error::UnsupportedCompressionMethod(method) => {
            unsupported(format!("unsupported compression method: {method}"))
        }
        _ => corrupt(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::lzma2_threads;
    use crate::install::testing::{
        Install, check_auto, check_extracts, check_extracts_with_links, check_fails, check_resumes,
        check_resumes_with_links, extracted_size, lose_a_page, mixed_data, tree,
    };
    use sevenz_turbo::{
        ArchiveEntry, ArchiveWriter, EncoderMethod, SourceReader, encoder_options::Lzma2Options,
    };
    use std::{
        io::{self, Cursor},
        time::Duration,
    };

    const RESUME_SLACK: u64 = 64 * 1024 + 4096;

    fn writer() -> ArchiveWriter<Cursor<Vec<u8>>> {
        let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
        writer.set_content_methods(vec![EncoderMethod::LZMA2.into()]);
        writer
    }

    fn build(files: &[(&str, impl AsRef<[u8]>)], solid: bool) -> Vec<u8> {
        let mut writer = writer();
        let (streams, empty): (Vec<_>, Vec<_>) = files
            .iter()
            .map(|(name, data)| (*name, data.as_ref()))
            .partition(|(name, data)| !name.ends_with('/') && !data.is_empty());

        if solid {
            let entries = streams.iter().map(|(name, _)| ArchiveEntry::new_file(name));
            let readers = streams.iter().map(|&(_, data)| SourceReader::from(data));
            writer
                .push_archive_entries(entries.collect(), readers.collect())
                .unwrap();
        } else {
            for (name, data) in streams {
                writer
                    .push_archive_entry(ArchiveEntry::new_file(name), Some(data))
                    .unwrap();
            }
        }

        for (name, _) in empty {
            let entry = match name.strip_suffix('/') {
                Some(dir) => ArchiveEntry::new_directory(dir),
                None => ArchiveEntry::new_file(name),
            };
            writer.push_archive_entry(entry, None::<&[u8]>).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn game() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("game.exe", mixed_data(700_000)),
            ("data/level1.pak", mixed_data(150_000)),
            ("data/level2.pak", mixed_data(300_000)),
            ("data/empty.txt", Vec::new()),
            ("readme.txt", b"hello".to_vec()),
            ("saves/", Vec::new()),
        ]
    }

    #[test]
    fn extracts_solid_and_non_solid_archives() {
        let files = game();
        for solid in [true, false] {
            check_extracts(&build(&files, solid), &tree(&files));
        }
    }

    #[test]
    fn extracts_lzma2_split_into_independent_runs() {
        const RUN: u32 = 256 * 1024;
        let content = mixed_data(16 * RUN as usize);
        let mut options = Lzma2Options::from_level_mt(1, 4, RUN.into());
        options.set_dictionary_size(RUN);
        let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
        writer.set_content_methods(vec![options.into()]);
        writer
            .push_archive_entry(ArchiveEntry::new_file("game.pak"), Some(&content[..]))
            .unwrap();
        let file = writer.finish().unwrap().into_inner();

        check_extracts(&file, &tree(&[("game.pak", &content)]));
    }

    #[test]
    fn gives_lzma2_a_thread_per_waiting_run_up_to_the_core_count() {
        for (pending_runs, threads) in [(0, 1), (1, 2), (2, 3), (3, 4), (8, 4), (usize::MAX, 4)] {
            assert_eq!(
                lzma2_threads(pending_runs, 4),
                threads,
                "{pending_runs} runs"
            );
        }
    }

    #[test]
    fn measures_the_extracted_size() {
        let files = game();
        let size = files.iter().map(|(_, data)| data.len() as u64).sum();
        assert_eq!(extracted_size(&build(&files, true)), Some(size));
    }

    #[test]
    fn resumes_non_solid_archives() {
        let files = game();
        check_resumes(&build(&files, false), &tree(&files), 7919, RESUME_SLACK);
    }

    #[test]
    fn resumes_solid_archives_from_the_spool() {
        let files = game();
        check_resumes(&build(&files, true), &tree(&files), 7919, RESUME_SLACK);
    }

    #[test]
    fn resumes_a_spooled_block_with_no_checkpoint_before_it() {
        let files = [("small", mixed_data(4)), ("big", mixed_data(300_000))];
        let file = build(&files, false);
        let install = Install::new();
        let extract =
            |budget| install.extract_checkpointing_every(&file, "v1", budget, Duration::MAX);

        let (interrupted, first) = extract(file.len() as u64 * 3 / 4);
        interrupted.unwrap_err();
        let (resumed, second) = extract(u64::MAX);

        resumed.unwrap();
        let again = (first + second).saturating_sub(file.len() as u64);
        assert!(again <= RESUME_SLACK, "{again} bytes downloaded again");
    }

    #[test]
    fn downloads_a_corrupt_spool_again() {
        let files = game();
        let file = build(&files, true);
        let install = Install::new();
        install
            .extract(&file, "v1", file.len() as u64 / 2)
            .0
            .unwrap_err();
        lose_a_page(
            &install
                .scratch_file("spool")
                .expect("the block was spooled"),
        );

        let _ = install.extract(&file, "v1", u64::MAX);
        install.extract(&file, "v1", u64::MAX).0.unwrap();

        assert_eq!(install.tree(), tree(&files));
    }

    #[test]
    fn fails_on_corrupt_data() {
        let mut file = build(&game(), true);
        file[200_000] ^= 1;
        check_fails(&file, io::ErrorKind::InvalidData);
    }

    /// A 7z of one file packed with `method`.
    fn packed_file(method: &[u8], properties: &[u8]) -> Vec<u8> {
        let mut header = vec![0x01, 0x04, 0x06, 0x00, 0x01, 0x09, 0x01, 0x00, 0x07, 0x0B];
        header.extend([0x01, 0x00, 0x01]);
        header.extend(coder(method, properties));
        header.extend([0x0C, 0xF1, 0, 0, 0, 0]);
        header.extend([
            0x00, 0x00, 0x05, 0x01, 0x11, 0x05, 0x00, b'a', 0, 0, 0, 0x00, 0x00,
        ]);
        with_header(header)
    }

    /// A 7z whose header is packed with `method`.
    fn packed_header(method: &[u8], properties: &[u8]) -> Vec<u8> {
        let mut header = vec![0x17, 0x06, 0x00, 0x01, 0x09, 0x01, 0x00, 0x07, 0x0B];
        header.extend([0x01, 0x00, 0x01]);
        header.extend(coder(method, properties));
        header.extend([0x0C, 0x05, 0x00, 0x00]);
        with_header(header)
    }

    fn coder(method: &[u8], properties: &[u8]) -> Vec<u8> {
        let mut coder = [&[method.len() as u8], method].concat();
        if !properties.is_empty() {
            coder[0] |= 0x20;
            coder.push(properties.len() as u8);
            coder.extend(properties);
        }
        coder
    }

    fn with_header(header: Vec<u8>) -> Vec<u8> {
        let packed = [0x00];
        let mut start = (packed.len() as u64).to_le_bytes().to_vec();
        start.extend((header.len() as u64).to_le_bytes());
        start.extend(crc32fast::hash(&header).to_le_bytes());
        let mut file = b"7z\xBC\xAF\x27\x1C\x00\x04".to_vec();
        file.extend(crc32fast::hash(&start).to_le_bytes());
        file.extend([start, packed.to_vec(), header].concat());
        file
    }

    #[test]
    fn refuses_dictionaries_over_the_memory_cap() {
        let file = packed_file(EncoderMethod::ID_LZMA2, &[40]);

        let error = check_fails(&file, io::ErrorKind::Unsupported);

        assert!(error.to_string().contains("memory"), "{error}");
        check_auto("game.7z", &file, None);
    }

    #[test]
    fn refuses_methods_it_cannot_decode() {
        for (method, properties, reason) in [
            (EncoderMethod::ID_DEFLATE, &[][..], "DEFLATE"),
            (&[0x7F], &[], "[127]"),
            (EncoderMethod::ID_AES256_SHA256, &[19], "password"),
        ] {
            for file in [
                packed_file(method, properties),
                packed_header(method, properties),
            ] {
                let error = check_fails(&file, io::ErrorKind::Unsupported);

                assert!(error.to_string().contains(reason), "{error}");
                check_auto("game.7z", &file, None);
            }
        }
    }

    fn with_attributes(name: &str, attributes: u32) -> ArchiveEntry {
        let mut entry = ArchiveEntry::new_file(name);
        entry.has_windows_attributes = true;
        entry.windows_attributes = attributes;
        entry
    }

    fn unix_symlink(name: &str) -> ArchiveEntry {
        with_attributes(name, 0x8000 | (0o120_777 << 16))
    }

    fn build_entries(entries: Vec<(ArchiveEntry, &[u8])>, solid: bool) -> Vec<u8> {
        let mut writer = writer();
        if solid {
            let (entries, data): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
            let readers = data.into_iter().map(SourceReader::from).collect();
            writer.push_archive_entries(entries, readers).unwrap();
        } else {
            for (entry, data) in entries {
                writer.push_archive_entry(entry, Some(data)).unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn creates_unix_symlinks_but_skips_windows_ones() {
        let file = build_entries(
            vec![
                (unix_symlink("unix"), b"file"),
                // Windows symlinks and junctions hold reparse data.
                (
                    with_attributes("windows", 0x420),
                    b"\x0c\x00\x00\xa0reparse",
                ),
                (ArchiveEntry::new_file("file"), b"data"),
            ],
            false,
        );

        check_extracts_with_links(&file, &tree(&[("file", "data")]), &[("unix", "file")]);
    }

    #[test]
    fn resumes_with_the_symlinks_seen_before_stopping() {
        let (big, other) = (mixed_data(300_000), mixed_data(200_000));
        let entries = || {
            vec![
                (ArchiveEntry::new_file("big.bin"), &big[..]),
                (unix_symlink("big.link"), b"big.bin"),
                (ArchiveEntry::new_file("other.bin"), &other[..]),
                (unix_symlink("dir/link"), b"x"),
                (ArchiveEntry::new_file("last.bin"), &big[..]),
            ]
        };
        let expected = tree(&[("big.bin", &big), ("other.bin", &other), ("last.bin", &big)]);
        let links = [("big.link", "big.bin"), ("dir/link", "x")];

        for solid in [true, false] {
            let file = build_entries(entries(), solid);
            check_resumes_with_links(&file, &expected, &links, 7919, RESUME_SLACK);
        }
    }

    #[test]
    fn skips_entries_outside_the_target_dir() {
        let files = [("../outside.txt", "x"), ("inside.txt", "y")];
        for solid in [true, false] {
            check_extracts(&build(&files, solid), &tree(&[("inside.txt", "y")]));
        }
    }
}
