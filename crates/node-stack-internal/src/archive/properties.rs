//! Properties of the extraction of drawn tar streams, for each origin.
//!
//! An archive of the entries its origin holds extracts to exactly those
//! entries: each file with its bytes, each directory, and each symbolic link
//! with its target, under `bin/` for the release archive of peppy, with links
//! to anywhere for the archive built here. An entry whose path has a `..` or a
//! root component is refused as an unsafe path, whatever its origin and its
//! type. An entry that a node source or the release archive of peppy does not
//! hold (a type other than a file, a directory or a symbolic link, a symbolic
//! link whose target can leave the archive, or, in the release archive, an
//! entry outside `bin/`) is refused, and nothing is written at its path. A
//! link target too long for the link name field of its header comes in a GNU
//! long link entry (`K`), and each rule reads the whole target. A stream is
//! refused exactly when the reader takes more bytes from it than its bound.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use hegel::TestCase;
use hegel::generators::{self as gs, Generator, PrintableGenerator};
use tar::EntryType;

use super::test_support::{END_OF_ARCHIVE, NAME_FIELD_BYTES, raw_entry};
use super::{
    ArchiveOrigin, PEPPY_RELEASE_ROOT_DIR, extract_bounded_tar, extract_tar, unsafe_path_error,
};

/// The name of each drawn archive in the errors.
const ARCHIVE_NAME: &str = "drawn.tar";

/// The most `..` components of a drawn path.
const MAX_PARENT_STEPS: usize = 3;

/// The most drawn entries of an archive, besides its root (`./`).
const MAX_ENTRIES: usize = 6;

/// The most bytes of a drawn file: more than two 512-byte blocks, so the data
/// of a file ends at each place in a block.
const MAX_FILE_BYTES: usize = 1100;

/// The bytes of the end of an archive that the reader takes: it stops at the
/// first of the two zero blocks.
const END_BYTES_READ: usize = END_OF_ARCHIVE.len() / 2;

/// The farthest a drawn bound sits from the bytes the reader takes: two
/// blocks. Half the drawn bounds sit within one byte of them.
const MAX_BOUND_OFFSET: i64 = 1024;

/// The permission bits of a drawn directory, which its owner can list and
/// enter.
const DIRECTORY_MODE: u32 = 0o755;

/// The permission bits of each other drawn entry.
const ENTRY_MODE: u32 = 0o644;

/// The name that GNU tar gives the entry that carries a long link target.
const LONG_LINK_NAME: &str = "././@LongLink";

const ORIGINS: [ArchiveOrigin; 3] = [
    ArchiveOrigin::BuiltHere,
    ArchiveOrigin::NodeSource,
    ArchiveOrigin::PeppyRelease,
];

/// The origins whose archives hold some entries alone.
const CHECKED_ORIGINS: [ArchiveOrigin; 2] =
    [ArchiveOrigin::NodeSource, ArchiveOrigin::PeppyRelease];

/// What a path of an extracted tree holds.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    File(Vec<u8>),
    Directory,
    Link(String),
}

/// Each path below a directory, by its components, with what it holds.
type Tree = BTreeMap<Vec<String>, Content>;

/// One entry of a drawn stream: its path as normal components, sometimes
/// behind `./`, and its header.
#[derive(Debug, Clone)]
struct Entry {
    path: Vec<String>,
    dot_prefix: bool,
    typeflag: u8,
    link_name: String,
    data: Vec<u8>,
}

impl Entry {
    fn directory(path: Vec<String>, dot_prefix: bool) -> Self {
        Self {
            path,
            dot_prefix,
            typeflag: EntryType::Directory.as_byte(),
            link_name: String::new(),
            data: Vec::new(),
        }
    }

    fn link(path: Vec<String>, dot_prefix: bool, target: String) -> Self {
        Self {
            path,
            dot_prefix,
            typeflag: EntryType::Symlink.as_byte(),
            link_name: target,
            data: Vec::new(),
        }
    }

    fn is_directory(&self) -> bool {
        EntryType::new(self.typeflag).is_dir()
    }

    /// The path the header names: a directory ends with `/`, and the root of
    /// the archive is `./`.
    fn name(&self) -> String {
        let prefix = if self.dot_prefix { "./" } else { "" };
        let suffix = if self.is_directory() && !self.path.is_empty() {
            "/"
        } else {
            ""
        };
        format!("{prefix}{}{suffix}", self.path.join("/"))
    }

    /// The header and data of the entry, after a GNU long link entry that
    /// carries its link name when the link name field cannot hold it.
    fn encode(&self) -> Vec<u8> {
        let mode = if self.is_directory() {
            DIRECTORY_MODE
        } else {
            ENTRY_MODE
        };
        if self.link_name.len() <= NAME_FIELD_BYTES {
            return raw_entry(
                &self.name(),
                self.typeflag,
                mode,
                &self.link_name,
                &self.data,
            );
        }
        let long_link = format!("{}\0", self.link_name);
        [
            raw_entry(
                LONG_LINK_NAME,
                EntryType::GNULongLink.as_byte(),
                ENTRY_MODE,
                "",
                long_link.as_bytes(),
            ),
            raw_entry(&self.name(), self.typeflag, mode, "", &self.data),
        ]
        .concat()
    }

    /// What the extraction of an entry of a type that an archive holds leaves
    /// at its path.
    fn content(&self) -> Content {
        match EntryType::new(self.typeflag) {
            EntryType::Directory => Content::Directory,
            EntryType::Symlink => Content::Link(self.link_name.clone()),
            _ => Content::File(self.data.clone()),
        }
    }
}

/// Every typeflag whose entry type `holds` accepts.
fn typeflags_where(holds: impl Fn(EntryType) -> bool) -> Vec<u8> {
    (0..=u8::MAX)
        .filter(|&typeflag| holds(EntryType::new(typeflag)))
        .collect()
}

/// The types that a node source and the release archive of peppy hold, which
/// `refuse_a_foreign_entry` lets through.
fn is_held(kind: EntryType) -> bool {
    matches!(
        kind,
        EntryType::Regular | EntryType::Continuous | EntryType::Directory | EntryType::Symlink
    )
}

/// The types that a stream never yields as an entry: the extension headers
/// that the tar reader reads into the next entry (`x`, `L`, `K`), and the
/// sparse type, which it reads from a GNU header alone (`S`).
fn is_read_by_the_reader(kind: EntryType) -> bool {
    kind.is_pax_local_extensions()
        || kind.is_gnu_longname()
        || kind.is_gnu_longlink()
        || kind.is_gnu_sparse()
}

/// The typeflags of a file.
fn file_typeflags() -> Vec<u8> {
    typeflags_where(|kind| matches!(kind, EntryType::Regular | EntryType::Continuous))
}

fn is_device(kind: EntryType) -> bool {
    kind.is_character_special() || kind.is_block_special()
}

/// The typeflags of the entries that a stream yields and that a node source
/// and the release archive of peppy do not hold, as often from each arm of
/// `refuse_a_foreign_entry` that refuses a type: hard links, devices, FIFOs,
/// and every other type.
#[hegel::composite]
fn foreign_typeflags(tc: &TestCase) -> u8 {
    let arms = [
        typeflags_where(|kind| kind.is_hard_link()),
        typeflags_where(is_device),
        typeflags_where(|kind| kind.is_fifo()),
        typeflags_where(|kind| {
            !is_read_by_the_reader(kind)
                && !is_held(kind)
                && !kind.is_hard_link()
                && !is_device(kind)
                && !kind.is_fifo()
        }),
    ];
    let arm = tc.draw(gs::integers::<usize>().max_value(arms.len() - 1));
    tc.draw(gs::sampled_from(arms[arm].as_slice()))
}

/// The typeflags of every entry that a stream yields: the held types as
/// often as the foreign ones.
fn entry_typeflags() -> impl PrintableGenerator<u8> {
    hegel::one_of!(
        gs::sampled_from(typeflags_where(is_held)),
        foreign_typeflags()
    )
}

/// The characters of a drawn path component: the letters of `bin` and a dot,
/// so that names collide, nest, read as `bin`, and begin or end with dots.
fn component_alphabet() -> String {
    format!("{PEPPY_RELEASE_ROOT_DIR}.")
}

/// Normal path components: short names over [`component_alphabet`].
fn component_names() -> impl PrintableGenerator<String> {
    gs::text()
        .alphabet(&component_alphabet())
        .min_size(1)
        .max_size(4)
        .filter(|name: &String| name != "." && name != "..")
}

/// `target`, or, for half the draws, `target` with one more normal component
/// that the link name field of a header cannot hold.
fn sometimes_long(tc: &TestCase, target: String) -> String {
    if !tc.draw(gs::booleans()) {
        return target;
    }
    let long: String = tc.draw(
        gs::text()
            .alphabet(&component_alphabet())
            .min_size(NAME_FIELD_BYTES + 1)
            .max_size(2 * NAME_FIELD_BYTES),
    );
    let separator = if target.ends_with('/') { "" } else { "/" };
    format!("{target}{separator}{long}")
}

/// Path components with from `min_steps` to [`MAX_PARENT_STEPS`] `..` among
/// normal ones.
#[hegel::composite]
fn with_parent_steps(tc: &TestCase, min_steps: usize) -> Vec<String> {
    let normals: Vec<String> = tc.draw(gs::vecs(component_names()).max_size(3));
    let steps = tc.draw(
        gs::integers::<usize>()
            .min_value(min_steps)
            .max_value(MAX_PARENT_STEPS),
    );
    (0..steps).fold(normals, |components, _| {
        let at = tc.draw(gs::integers::<usize>().max_value(components.len()));
        inserted(&components, at, "..".to_owned())
    })
}

/// Paths that can leave the directory they are read from: an absolute path,
/// or a relative path with a `..`, sometimes behind `./`.
#[hegel::composite]
fn leaving_paths(tc: &TestCase) -> String {
    let rooted = tc.draw(gs::booleans());
    let components = tc.draw(with_parent_steps(usize::from(!rooted)));
    let prefix = if rooted {
        "/"
    } else if tc.draw(gs::booleans()) {
        "./"
    } else {
        ""
    };
    format!("{prefix}{}", components.join("/"))
}

/// Link targets that stay in the archive: a relative path of normal
/// components, sometimes behind `./`.
#[hegel::composite]
fn inside_targets(tc: &TestCase) -> String {
    let components: Vec<String> = tc.draw(gs::vecs(component_names()).min_size(1).max_size(3));
    let prefix = if tc.draw(gs::booleans()) { "./" } else { "" };
    format!("{prefix}{}", components.join("/"))
}

/// The link targets that an archive of `origin` holds: anywhere for the
/// archive built here, inside the archive for the others, sometimes too long
/// for the link name field.
#[hegel::composite]
fn held_targets(tc: &TestCase, origin: ArchiveOrigin) -> String {
    let target = if origin == ArchiveOrigin::BuiltHere && tc.draw(gs::booleans()) {
        tc.draw(leaving_paths())
    } else {
        tc.draw(inside_targets())
    };
    sometimes_long(tc, target)
}

/// The paths that an archive of `origin` holds: `bin` and what is under it
/// for the release archive of peppy, any relative path for the others.
#[hegel::composite]
fn held_paths(tc: &TestCase, origin: ArchiveOrigin) -> Vec<String> {
    match origin {
        ArchiveOrigin::PeppyRelease => {
            let below: Vec<String> = tc.draw(gs::vecs(component_names()).max_size(2));
            [vec![PEPPY_RELEASE_ROOT_DIR.to_owned()], below].concat()
        }
        ArchiveOrigin::BuiltHere | ArchiveOrigin::NodeSource => {
            tc.draw(gs::vecs(component_names()).min_size(1).max_size(3))
        }
    }
}

/// An entry that an archive of `origin` holds: a file, a directory, or a
/// symbolic link.
#[hegel::composite]
fn held_entries(tc: &TestCase, origin: ArchiveOrigin) -> Entry {
    let path = tc.draw(held_paths(origin));
    let dot_prefix = tc.draw(gs::booleans());
    match tc.draw(gs::integers::<u8>().max_value(2)) {
        0 => Entry {
            path,
            dot_prefix,
            typeflag: tc.draw(gs::sampled_from(file_typeflags())),
            link_name: String::new(),
            data: tc.draw(gs::binary().max_size(MAX_FILE_BYTES)),
        },
        1 => Entry::directory(path, dot_prefix),
        _ => Entry::link(path, dot_prefix, tc.draw(held_targets(origin))),
    }
}

/// The entries of an archive of `origin`: distinct paths, a directory at each
/// path that holds another entry, and sometimes the root of the archive
/// itself (`./`).
#[hegel::composite]
fn archives(tc: &TestCase, origin: ArchiveOrigin) -> Vec<Entry> {
    let drawn: Vec<Entry> = tc.draw(
        gs::vecs(held_entries(origin))
            .max_size(MAX_ENTRIES)
            .unique_by(|entry: &Entry| entry.path.clone()),
    );
    let holders: BTreeSet<Vec<String>> = drawn
        .iter()
        .flat_map(|entry| (1..entry.path.len()).map(|depth| entry.path[..depth].to_vec()))
        .collect();
    let entries: Vec<Entry> = drawn
        .into_iter()
        .map(|entry| {
            if holders.contains(&entry.path) {
                Entry::directory(entry.path, entry.dot_prefix)
            } else {
                entry
            }
        })
        .collect();
    match tc.draw(gs::optional(
        gs::integers::<usize>().max_value(entries.len()),
    )) {
        Some(at) => inserted(&entries, at, Entry::directory(Vec::new(), true)),
        None => entries,
    }
}

/// An entry that an archive of `origin` does not hold: a type it does not
/// hold, a symbolic link whose target can leave the archive (sometimes too
/// long for the link name field), or, in the release archive of peppy, an
/// entry that a node source holds, outside `bin/`.
#[hegel::composite]
fn foreign_entries(tc: &TestCase, origin: ArchiveOrigin) -> Entry {
    let ways = if origin == ArchiveOrigin::PeppyRelease {
        2
    } else {
        1
    };
    let way = tc.draw(gs::integers::<u8>().max_value(ways));
    if way == 2 {
        let outside = tc.draw(held_entries(ArchiveOrigin::NodeSource));
        tc.assume(outside.path[0] != PEPPY_RELEASE_ROOT_DIR);
        return outside;
    }
    let path = tc.draw(held_paths(origin));
    let dot_prefix = tc.draw(gs::booleans());
    if way == 1 {
        let target = tc.draw(leaving_paths());
        return Entry::link(path, dot_prefix, sometimes_long(tc, target));
    }
    Entry {
        path,
        dot_prefix,
        typeflag: tc.draw(foreign_typeflags()),
        link_name: tc.draw(inside_targets()),
        data: Vec::new(),
    }
}

/// `items` with `item` before the one at `at`.
fn inserted<T: Clone>(items: &[T], at: usize, item: T) -> Vec<T> {
    [&items[..at], &[item], &items[at..]].concat()
}

/// The tar stream of the entries that `encoded` holds, ended by
/// [`END_OF_ARCHIVE`].
fn stream(encoded: &[Vec<u8>]) -> Vec<u8> {
    [encoded.concat(), END_OF_ARCHIVE.to_vec()].concat()
}

/// The tar stream of `entries`.
fn stream_of(entries: &[Entry]) -> Vec<u8> {
    stream(&entries.iter().map(Entry::encode).collect::<Vec<_>>())
}

/// The tar stream of `entries`, with the encoded entry `extra` before the
/// entry at `at`.
fn stream_with(entries: &[Entry], at: usize, extra: Vec<u8>) -> Vec<u8> {
    let encoded: Vec<Vec<u8>> = entries.iter().map(Entry::encode).collect();
    stream(&inserted(&encoded, at, extra))
}

/// What the extraction of `entries` leaves: each entry at its path, and a
/// directory at each path that holds one.
fn tree_of(entries: &[Entry]) -> Tree {
    entries
        .iter()
        .flat_map(|entry| {
            (1..entry.path.len())
                .map(|depth| (entry.path[..depth].to_vec(), Content::Directory))
                .chain(std::iter::once((entry.path.clone(), entry.content())))
        })
        .filter(|(path, _)| !path.is_empty())
        .collect()
}

/// What `directory` holds, without following a symbolic link.
fn tree_under(directory: &Path) -> Tree {
    std::fs::read_dir(directory)
        .expect("the directory lists")
        .flat_map(|listed| {
            let listed = listed.expect("an entry of the directory");
            let name = listed.file_name().into_string().expect("a UTF-8 name");
            let path = listed.path();
            let file_type = listed.file_type().expect("the type of an entry");
            let (content, below) = if file_type.is_symlink() {
                let target = std::fs::read_link(&path).expect("the link reads");
                let target = target
                    .into_os_string()
                    .into_string()
                    .expect("a UTF-8 target");
                (Content::Link(target), Tree::new())
            } else if file_type.is_dir() {
                (Content::Directory, tree_under(&path))
            } else {
                assert!(file_type.is_file(), "{} is a file", path.display());
                let bytes = std::fs::read(&path).expect("the file reads");
                (Content::File(bytes), Tree::new())
            };
            std::iter::once((vec![name.clone()], content))
                .chain(
                    below
                        .into_iter()
                        .map(move |(path, content)| ([vec![name.clone()], path].concat(), content)),
                )
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether an entry at `path` lands where `tree` holds nothing: no entry
/// there, and no file or link on the way to it.
fn is_free(tree: &Tree, path: &[String]) -> bool {
    !tree.contains_key(path)
        && (1..path.len()).all(|depth| {
            tree.get(&path[..depth])
                .is_none_or(|content| *content == Content::Directory)
        })
}

#[hegel::test]
fn an_archive_of_held_entries_extracts_to_exactly_them(tc: TestCase) {
    let origin = tc.draw(gs::sampled_from(ORIGINS.to_vec()));
    let entries = tc.draw(archives(origin));
    let destination = tempfile::tempdir().expect("a destination");

    extract_tar(
        stream_of(&entries).as_slice(),
        ARCHIVE_NAME,
        destination.path(),
        origin,
    )
    .unwrap_or_else(|error| panic!("the archive extracts: {error}"));

    assert_eq!(tree_under(destination.path()), tree_of(&entries));
}

#[hegel::test]
fn an_entry_with_a_parent_or_root_component_is_an_unsafe_path(tc: TestCase) {
    let origin = tc.draw(gs::sampled_from(ORIGINS.to_vec()));
    let entries = tc.draw(archives(origin));
    let name = tc.draw(leaving_paths());
    let typeflag = tc.draw(entry_typeflags());
    let link_name = tc.draw(inside_targets());
    let at = tc.draw(gs::integers::<usize>().max_value(entries.len()));
    let unsafe_entry = raw_entry(&name, typeflag, ENTRY_MODE, &link_name, &[]);
    let destination = tempfile::tempdir().expect("a destination");

    let error = extract_tar(
        stream_with(&entries, at, unsafe_entry).as_slice(),
        ARCHIVE_NAME,
        destination.path(),
        origin,
    )
    .expect_err("an unsafe path is refused");

    assert_eq!(error, unsafe_path_error(ARCHIVE_NAME, Path::new(&name)));
}

#[hegel::test]
fn an_entry_that_its_origin_does_not_hold_is_refused_and_not_written(tc: TestCase) {
    let origin = tc.draw(gs::sampled_from(CHECKED_ORIGINS.to_vec()));
    let entries = tc.draw(archives(origin));
    let foreign = tc.draw(foreign_entries(origin));
    tc.assume(is_free(&tree_of(&entries), &foreign.path));
    let at = tc.draw(gs::integers::<usize>().max_value(entries.len()));
    let destination = tempfile::tempdir().expect("a destination");

    let error = extract_tar(
        stream_with(&entries, at, foreign.encode()).as_slice(),
        ARCHIVE_NAME,
        destination.path(),
        origin,
    )
    .expect_err("the entry is refused");

    let allowed_content = origin
        .allowed_content()
        .expect("the origin holds some entries alone");
    assert!(
        error.starts_with(&format!("Archive {ARCHIVE_NAME} holds "))
            && error.ends_with(&format!(" at {}: {allowed_content}", foreign.name())),
        "{error}"
    );
    let written = std::fs::symlink_metadata(destination.path().join(foreign.path.join("/")));
    assert!(written.is_err(), "{} is not written", foreign.name());
}

#[hegel::test]
fn a_stream_is_refused_exactly_when_the_reader_takes_more_than_its_bound(tc: TestCase) {
    let origin = tc.draw(gs::sampled_from(ORIGINS.to_vec()));
    let entries = tc.draw(archives(origin));
    let stream = stream_of(&entries);
    let read_bytes = (stream.len() - END_BYTES_READ) as u64;
    let offset = tc.draw(hegel::one_of!(
        gs::integers::<i64>().min_value(-1).max_value(1),
        gs::integers::<i64>()
            .min_value(-MAX_BOUND_OFFSET)
            .max_value(MAX_BOUND_OFFSET),
    ));
    let bound = read_bytes.saturating_add_signed(offset);
    let destination = tempfile::tempdir().expect("a destination");

    let extracted = extract_bounded_tar(
        stream.as_slice(),
        ARCHIVE_NAME,
        destination.path(),
        origin,
        bound,
    );

    assert_eq!(
        extracted.is_ok(),
        read_bytes <= bound,
        "{read_bytes} bytes read under a bound of {bound}: {extracted:?}"
    );
}
