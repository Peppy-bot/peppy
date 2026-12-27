use super::honez_source::ReleasedHonez;
use super::identifiers::rust_identifier_or;
use crate::generator::common::{
    CodecApi, CrateDeployMode, EmbeddedBuildHelpers, EmbeddedConfig, EmbeddedCoreNodeApi,
    EmbeddedPeppyCodec, EmbeddedPeppyMcpCatalog, EmbeddedPeppyMessagingInterface, EmbeddedPeppylib,
    WorkspacePackageMetadata, copy_dir_recursive, populate_cache_dir_once,
};
use crate::{
    error::{Error, Result},
    generator::{
        scaffold_tree::{
            ModuleEntry, TreeWriter, build_module_tree, group_artifacts_by_category,
            write_module_tree,
        },
        types::{CapnpSchema, InterfaceArtifact, ModuleCategory},
    },
};
use encoding::compile_capnp;
use rust_embed::Embed;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io;
use std::io::ErrorKind;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};
use syn::{Attribute, File, Item, parse_file, parse_quote};
use toml_edit::{DocumentMut, value};

pub(super) fn add_peppylib_dependencies(
    to_path: impl AsRef<Path>,
    peppy_dirs: &daemon_config::consts::PeppyDirs,
    deploy_mode: CrateDeployMode,
    codec_api: CodecApi,
) -> Result<()> {
    let to_path = to_path.as_ref();
    let libs_dir = to_path.parent().ok_or_else(|| {
        Error::Io(io::Error::new(
            ErrorKind::InvalidInput,
            "peppygen path has no parent directory",
        ))
    })?;

    deploy_rust_crates_to_shared_cache(
        libs_dir,
        peppy_dirs,
        deploy_mode,
        codec_api,
        ReleasedHonez::of_this_build().as_ref(),
    )?;
    generate_lib_structure(to_path, "../peppylib")?;

    Ok(())
}

pub(super) fn add_artifacts_to_lib(
    lib_path: impl AsRef<Path>,
    artifacts: Vec<InterfaceArtifact>,
) -> Result<()> {
    let lib_path = lib_path.as_ref();
    let src_dir = lib_path.join("src");
    fs::create_dir_all(&src_dir)?;

    let mut grouped = group_artifacts_by_category(artifacts);

    for category in ModuleCategory::ALL {
        let category_dir = prepare_category_dir(&src_dir, category)?;
        let category_file = category_module_path(&src_dir, category);
        let entries = grouped.remove(&category).unwrap_or_default();
        let tree = build_module_tree(entries);
        let mut writer = RustTreeWriter {
            category,
            category_file: &category_file,
        };
        write_module_tree(&category_dir, &tree, category, &mut writer)?;
    }

    Ok(())
}

/// Generates and writes the parameters struct to the library.
///
/// This function takes the node's parameters configuration and generates a Rust struct
/// that can be used to deserialize parameter values at runtime.
pub(super) fn add_parameters_to_lib(
    lib_path: impl AsRef<Path>,
    parameters: &config::ParameterSchema,
) -> Result<()> {
    let lib_path = lib_path.as_ref();
    let src_dir = lib_path.join("src");
    fs::create_dir_all(&src_dir)?;

    let parameters_file = src_dir.join("parameters.rs");
    let code = super::generate_parameters_struct(parameters)?;
    fs::write(&parameters_file, code)?;

    Ok(())
}

/// Writes the node's Cap'n Proto schemas under `src/capnp` and compiles them
/// into the crate's `capnp` module. A generation can run over the tree of an
/// earlier one, so the earlier `src/capnp` directory is removed first and
/// `src/capnp.rs` is always written: the crate keeps no schema of an interface
/// the node no longer has.
pub(super) fn add_capnp_schemas(
    schemas: &HashMap<String, CapnpSchema>,
    crate_root: &Path,
) -> Result<()> {
    let src_dir = crate_root.join("src");
    let capnp_dir = src_dir.join("capnp");
    if capnp_dir.exists() {
        fs::remove_dir_all(&capnp_dir)?;
    }
    if schemas.is_empty() {
        fs::write(
            src_dir.join("capnp.rs"),
            "// No Cap'n Proto schemas generated.\n",
        )?;
        return Ok(());
    }

    let mut entries: Vec<&CapnpSchema> = schemas.values().collect();
    entries.sort_by(|a, b| a.file_stem().cmp(b.file_stem()));

    fs::create_dir_all(&capnp_dir)?;

    let mut schema_paths = Vec::with_capacity(entries.len());
    for schema in entries {
        let file_path = capnp_dir.join(format!("{}.capnp", schema.file_stem()));
        fs::write(&file_path, schema.schema())?;
        schema_paths.push(file_path);
    }

    compile_capnp(&schema_paths, &src_dir).map_err(Error::MessageEncoding)?;
    Ok(())
}

fn symlink_dir(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(original, link);
}

/// Normalizes a vendored crate's `Cargo.toml` for the flat `.peppy/libs` layout:
/// replaces workspace-inherited fields (`version.workspace = true`, etc.) with
/// concrete values, drops the lint table, renames the `peppylib-rs` source
/// package back to `peppylib` (the name every generated node depends on),
/// flattens inter-crate `path` dependencies to flat siblings, and names the
/// tag of `released_honez`, the honez of a release build, in each dependency
/// on the honez repository.
fn localize_cargo_toml(
    cargo_toml_path: &Path,
    metadata: &WorkspacePackageMetadata,
    released_honez: Option<&ReleasedHonez>,
) -> Result<()> {
    if !cargo_toml_path.exists() {
        return Ok(());
    }

    let contents = fs::read_to_string(cargo_toml_path)?;
    let mut doc: DocumentMut = contents
        .parse()
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;

    if let Some(package) = doc.get_mut("package").and_then(|p| p.as_table_mut()) {
        if inherits_from_workspace(package, "version") {
            package.insert("version", value(metadata.version));
        }

        if inherits_from_workspace(package, "edition") {
            package.insert("edition", value(metadata.edition));
        }

        if inherits_from_workspace(package, "rust-version") {
            package.insert("rust-version", value(metadata.rust_version));
        }

        if inherits_from_workspace(package, "license") {
            package.insert("license", value(metadata.license));
        }

        if inherits_from_workspace(package, "authors") {
            package.remove("authors");
        }

        // The crate is named `peppylib-rs` in the peppy-shared workspace, but it
        // is vendored into `.peppy/libs/peppylib` (lib name already `peppylib`).
        // Rename the package back to `peppylib` so every generated node's
        // `peppylib = { path = ".peppy/libs/peppylib" }` resolves unchanged.
        if package.get("name").and_then(|n| n.as_str()) == Some(PEPPYLIB_SOURCE_NAME) {
            package.insert("name", value(PEPPYLIB_VENDORED_NAME));
        }
    }

    // The lint levels are those of the workspace the crate comes from. A
    // vendored crate is a dependency of the node and has no workspace to
    // take them from.
    doc.remove("lints");

    // Vendored crates never run their own tests, and their dev-dependencies
    // can break resolution in the flat layout (peppylib-rs's cyclic
    // self-dev-dependency stops resolving once the package is renamed to
    // `peppylib`). Strip them, including target-specific tables, and the
    // test and bench targets, whose sources the vendored copy leaves out.
    doc.remove("dev-dependencies");
    doc.remove("test");
    doc.remove("bench");
    if let Some(targets) = doc.get_mut("target").and_then(|t| t.as_table_mut()) {
        let target_keys: Vec<String> = targets.iter().map(|(key, _)| key.to_string()).collect();
        for key in target_keys {
            if let Some(target) = targets.get_mut(&key).and_then(|t| t.as_table_mut()) {
                target.remove("dev-dependencies");
            }
        }
    }

    normalize_vendored_path_deps(&mut doc);
    if let Some(honez) = released_honez {
        honez.name_in(&mut doc);
    }

    fs::write(cargo_toml_path, doc.to_string())?;
    Ok(())
}

/// Whether the `[package]` field `key` takes its value from the workspace,
/// in the dotted form (`key.workspace = true`) or the inline-table form
/// (`key = { workspace = true }`).
fn inherits_from_workspace(package: &toml_edit::Table, key: &str) -> bool {
    package
        .get(key)
        .and_then(|field| field.as_table_like())
        .and_then(|table| table.get("workspace"))
        .and_then(toml_edit::Item::as_bool)
        == Some(true)
}

/// One crate of the vendored `.peppy/libs` cache: its directory there, the
/// hash and copy steps of its embedded files, and the nodes that get it.
struct VendoredCrate {
    dir_name: &'static str,
    hash_into: fn(&mut Sha256, &str),
    copy_into: fn(&str, &Path, &WorkspacePackageMetadata, Option<&ReleasedHonez>) -> Result<()>,
    only_with_codec_api: bool,
}

impl VendoredCrate {
    /// The vendored crate whose files `E` embeds, laid out under `dir_name`,
    /// which every node gets.
    const fn embedded<E: Embed>(dir_name: &'static str) -> Self {
        Self {
            dir_name,
            hash_into: hash_embedded_crate::<E>,
            copy_into: copy_embedded_crate::<E>,
            only_with_codec_api: false,
        }
    }

    /// The vendored crate whose files `E` embeds, laid out under `dir_name`,
    /// which only a node that asks for the codec API gets.
    const fn embedded_for_codec_api<E: Embed>(dir_name: &'static str) -> Self {
        Self {
            only_with_codec_api: true,
            ..Self::embedded::<E>(dir_name)
        }
    }

    /// Whether a node with `codec_api` gets the crate.
    fn is_given_to(&self, codec_api: CodecApi) -> bool {
        !self.only_with_codec_api || codec_api == CodecApi::Asked
    }
}

/// Crates the vendored `.peppy/libs` cache lays out as flat siblings, in the
/// order they are hashed into the cache key, staged and deployed.
/// A `path` dependency whose final component is one of these is rewritten to
/// `../<crate>` so it resolves in the flat cache however the source manifest
/// spells the way to its sibling. The source crates live in the sealed
/// `peppy-shared` tree, so a sibling is all such a path can name.
const VENDORED_CRATES: [VendoredCrate; 7] = [
    VendoredCrate::embedded::<EmbeddedPeppylib>("peppylib"),
    VendoredCrate::embedded::<EmbeddedPeppyMessagingInterface>("peppy-messaging-interface"),
    VendoredCrate::embedded::<EmbeddedConfig>("peppy-config-model"),
    VendoredCrate::embedded::<EmbeddedCoreNodeApi>("core-node-api"),
    VendoredCrate::embedded::<EmbeddedBuildHelpers>("build-helpers"),
    VendoredCrate::embedded_for_codec_api::<EmbeddedPeppyCodec>("peppy-codec"),
    VendoredCrate::embedded_for_codec_api::<EmbeddedPeppyMcpCatalog>("peppy-mcp-catalog"),
];

/// The name of `peppylib` in `peppy-shared`, as its package and as its
/// directory: the vendored layout names it [`PEPPYLIB_VENDORED_NAME`].
const PEPPYLIB_SOURCE_NAME: &str = "peppylib-rs";
/// The name of `peppylib` in the vendored layout, as its package and as its
/// directory: the name every generated node depends on (its lib name is
/// `peppylib` in both layouts).
const PEPPYLIB_VENDORED_NAME: &str = "peppylib";

/// Returns the flattened `../<crate>` path for `current` if its final component
/// names a vendored sibling crate, or the `peppy-shared` directory of one,
/// otherwise `None` (leave it untouched).
fn flatten_vendored_path(current: &str) -> Option<String> {
    let final_component = current.rsplit('/').next().unwrap_or(current);
    let vendored_name = match final_component {
        PEPPYLIB_SOURCE_NAME => PEPPYLIB_VENDORED_NAME,
        name => name,
    };
    VENDORED_CRATES
        .iter()
        .any(|vendored| vendored.dir_name == vendored_name)
        .then(|| format!("../{vendored_name}"))
}

/// Rewrites every intra-vendor `path` dependency of the `[dependencies]` and
/// `[build-dependencies]` tables in `doc` to a flat sibling so the deployed
/// flat-cache layout resolves, and a dependency on the package `peppylib-rs`
/// to the vendored package `peppylib`. Registry deps and non-vendored path
/// deps are left alone; `features` and other keys on the dependency are
/// preserved. Idempotent on manifests whose paths are already flat. The
/// dev-dependencies are not rewritten: [`localize_cargo_toml`] strips them
/// first.
fn normalize_vendored_path_deps(doc: &mut DocumentMut) {
    for table_name in ["dependencies", "build-dependencies"] {
        let Some(deps) = doc.get_mut(table_name).and_then(|t| t.as_table_mut()) else {
            continue;
        };
        for (_dep_name, item) in deps.iter_mut() {
            // The inline form `dep = { path = "..." }` and the full-table form
            // `[dependencies.dep]` alike.
            let Some(dependency) = item.as_table_like_mut() else {
                continue;
            };
            if let Some(path) = dependency.get_mut("path")
                && let Some(flat) = path.as_str().and_then(flatten_vendored_path)
            {
                *path = value(flat);
            }
            if let Some(package) = dependency.get_mut("package")
                && package.as_str() == Some(PEPPYLIB_SOURCE_NAME)
            {
                *package = value(PEPPYLIB_VENDORED_NAME);
            }
        }
    }
}

/// Copies all files from an embedded crate into `vendored_root/crate_dir`,
/// then localizes the `Cargo.toml` (see [`localize_cargo_toml`]).
fn copy_embedded_crate<E: Embed>(
    crate_dir: &str,
    vendored_root: &Path,
    metadata: &WorkspacePackageMetadata,
    released_honez: Option<&ReleasedHonez>,
) -> Result<()> {
    let destination_dir = vendored_root.join(crate_dir);
    if destination_dir.exists() {
        fs::remove_dir_all(&destination_dir)?;
    }

    for file_path in E::iter() {
        let file_path_str = file_path.as_ref();
        let destination = destination_dir.join(file_path_str);

        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }

        let content = E::get(file_path_str).ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                format!("embedded file not found: {file_path_str}"),
            )
        })?;
        fs::write(&destination, content.data.as_ref())?;

        // Set execute permissions on binary files in tools/ directory
        #[cfg(unix)]
        if file_path_str.starts_with("tools/") {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&destination)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&destination, perms)?;
        }
    }

    localize_cargo_toml(
        &destination_dir.join("Cargo.toml"),
        metadata,
        released_honez,
    )?;
    Ok(())
}

/// Mixes every file of one embedded crate into `hasher` in a deterministic
/// (sorted-by-path) order. A per-crate `label` and NUL domain separators keep
/// identically named files in different crates from colliding.
fn hash_embedded_crate<E: Embed>(hasher: &mut Sha256, label: &str) {
    hasher.update(label.as_bytes());
    hasher.update([0u8]);
    let mut names: Vec<String> = E::iter().map(|name| name.as_ref().to_string()).collect();
    names.sort();
    for name in names {
        // `get` cannot legitimately miss a name just returned by `iter`; skip
        // defensively rather than poison the whole key on a transient race.
        if let Some(file) = E::get(&name) {
            hasher.update(name.as_bytes());
            hasher.update([0u8]);
            hasher.update(file.data.as_ref());
            hasher.update([0u8]);
        }
    }
}

/// Cache key for the vendored Rust crates, derived from the **actual embedded
/// bytes that are about to be deployed** rather than a compile-time source
/// hash.
///
/// In debug builds `rust-embed` (no `debug-embed` feature) reads each crate's
/// source live from disk at call time, so this hash reflects the current
/// working tree, never a stale snapshot baked into the generator binary at its
/// last compile. That makes the shared cache self-invalidating: any source
/// change yields a new key and therefore a fresh deploy, even when cargo did not
/// rebuild the generator (e.g. a submodule checkout whose mtimes did not advance,
/// or a newly added file the build script's `rerun-if-changed` list never
/// watched). Keying on the deployed bytes also means the hash can never drift
/// out of agreement with the embed's own include/exclude rules.
///
/// In release builds the embed is compile-time, so `get` returns the embedded
/// bytes and this stays in lockstep with them (the build script's
/// `rerun-if-changed` registration keeps those embedded bytes fresh).
///
/// The tag of `released_honez` is part of the key: the deployed manifests
/// name it in place of the branch of the embedded ones.
fn vendored_crates_cache_key(released_honez: Option<&ReleasedHonez>) -> String {
    let mut hasher = Sha256::new();
    for vendored in &VENDORED_CRATES {
        (vendored.hash_into)(&mut hasher, vendored.dir_name);
    }
    if let Some(honez) = released_honez {
        hasher.update(honez.tag().as_bytes());
        hasher.update([0u8]);
    }
    let hash = hasher.finalize();
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}", &hex[..16], env!("CARGO_PKG_VERSION"))
}

/// Deploys the [`VENDORED_CRATES`] to a shared cache directory, then links or
/// copies them into `node_libs_dir`.
///
/// In `Symlink` mode (the default), creates symlinks from `node_libs_dir/{crate}`
/// to the shared cache. This avoids duplicating source files across nodes.
///
/// In `Copy` mode, copies the crate sources directly into `node_libs_dir`.
/// This is needed for container builds where symlinks to host paths would break.
///
/// The cache is keyed by a content hash of the embedded crate bytes
/// ([`vendored_crates_cache_key`]) + version, and uses file locking with a
/// staging directory for concurrent-safe deployment.
///
/// `released_honez` is the honez of a release build, whose tag the deployed
/// manifests name (see [`localize_cargo_toml`]).
fn deploy_rust_crates_to_shared_cache(
    node_libs_dir: &Path,
    peppy_dirs: &daemon_config::consts::PeppyDirs,
    deploy_mode: CrateDeployMode,
    codec_api: CodecApi,
    released_honez: Option<&ReleasedHonez>,
) -> Result<()> {
    let cache_key = vendored_crates_cache_key(released_honez);
    let cache_dir = peppy_dirs.rust_libs_cache_dir(&cache_key);

    populate_cache_dir_once(&cache_dir, |staging_dir| {
        let metadata = WorkspacePackageMetadata::embedded();
        for vendored in &VENDORED_CRATES {
            (vendored.copy_into)(vendored.dir_name, staging_dir, &metadata, released_honez)?;
        }
        Ok(())
    })?;

    // Link or copy every vendored crate that the node gets into node_libs_dir,
    // and remove the others that an earlier generation gave it. All crates
    // of the node are needed because the crates reference each other via
    // relative sibling paths (e.g., peppylib has `config = { package =
    // "peppy-config-model", path = "../peppy-config-model" }` and
    // build-dependencies), and Cargo resolves these paths relative to the
    // symlink location, not the target.
    for vendored in &VENDORED_CRATES {
        let dest = node_libs_dir.join(vendored.dir_name);
        if !vendored.is_given_to(codec_api) {
            remove_vendored_crate(&dest)?;
            continue;
        }
        let source = cache_dir.join(vendored.dir_name);

        match deploy_mode {
            CrateDeployMode::Symlink => link_vendored_crate(&source, &dest)?,
            CrateDeployMode::Copy => copy_vendored_crate(&source, &dest)?,
        }
    }

    Ok(())
}

/// Removes the vendored crate at `dest`, a symlink or a directory, when it is
/// there.
fn remove_vendored_crate(dest: &Path) -> Result<()> {
    match dest.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(dest)?,
        Ok(_) => fs::remove_dir_all(dest)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Makes `dest` a symlink to `source`, replacing a directory or a symlink to
/// another target at `dest`. A `dest` that already links to `source` is left
/// as it is.
fn link_vendored_crate(source: &Path, dest: &Path) -> Result<()> {
    match dest.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            if fs::read_link(dest).ok().as_deref() == Some(source) {
                return Ok(());
            }
            fs::remove_file(dest)?;
        }
        Ok(_) => fs::remove_dir_all(dest)?,
        Err(_) => {}
    }
    symlink_dir(source, dest)?;
    Ok(())
}

/// Replaces the directory at `dest`, or a symlink at `dest` whose target
/// exists, with a full copy of `source`.
fn copy_vendored_crate(source: &Path, dest: &Path) -> Result<()> {
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    copy_dir_recursive(source, dest)?;
    Ok(())
}

impl ModuleCategory {
    fn doc_label(self) -> &'static str {
        match self {
            Self::EmittedTopics => "emitted topics",
            Self::ConsumedTopics => "consumed topics",
            Self::ExposedServices => "exposed services",
            Self::ConsumedServices => "consumed services",
            Self::ExposedActions => "exposed actions",
            Self::ConsumedActions => "consumed actions",
            Self::PairedTopics => "paired topics",
            Self::WriteAccess => "write access",
            Self::Mock => "test mocks",
            Self::Fixtures => "test fixtures",
        }
    }
}

fn generate_lib_structure(to_path: impl AsRef<Path>, peppylib_path: &str) -> Result<()> {
    let to_path = to_path.as_ref();
    fs::create_dir_all(to_path)?;

    crate::generator::common::copy_embedded_templates("peppygen/rust", to_path, peppylib_path)
}

fn prepare_category_dir(src_dir: &Path, category: ModuleCategory) -> Result<PathBuf> {
    let category_dir = src_dir.join(category.dir_name());
    if category_dir.exists() {
        fs::remove_dir_all(&category_dir)?;
    }
    fs::create_dir_all(&category_dir)?;

    let category_file = category_module_path(src_dir, category);
    if category_file.exists() {
        fs::remove_file(&category_file)?;
    }

    Ok(category_dir)
}

fn category_module_path(src_dir: &Path, category: ModuleCategory) -> PathBuf {
    src_dir.join(format!("{}.rs", category.dir_name()))
}

/// [`TreeWriter`] that renders Rust modules: one `.rs` file per leaf and a
/// `pub mod ...;` listing per directory, written to `mod.rs` (or, at the root,
/// to the category's sibling `.rs` companion file). A renamed leaf keeps a
/// `// <raw>` provenance comment. The traversal and sibling de-duplication live
/// in the shared [`write_module_tree`] walker.
struct RustTreeWriter<'a> {
    category: ModuleCategory,
    /// The category's sibling `src/<category>.rs`, which receives the root
    /// index.
    category_file: &'a Path,
}

impl TreeWriter for RustTreeWriter<'_> {
    fn sanitize_module_name(raw: &str) -> String {
        sanitize_rust_module_name(raw)
    }

    fn write_leaf(
        &mut self,
        dir: &Path,
        module_name: &str,
        raw_name: &str,
        artifacts: &[InterfaceArtifact],
    ) -> Result<()> {
        write_leaf_module(dir, module_name, raw_name, artifacts, self.category)
    }

    fn write_index(&mut self, dir: &Path, entries: &[ModuleEntry], is_root: bool) -> Result<()> {
        let mut listing = String::new();
        for entry in entries {
            if entry.is_leaf && !entry.raw_name.is_empty() && entry.raw_name != entry.module_name {
                let _ = writeln!(listing, "// {}", entry.raw_name);
            }
            let _ = writeln!(listing, "pub mod {};", entry.module_name);
        }
        let target = if is_root {
            self.category_file.to_path_buf()
        } else {
            dir.join("mod.rs")
        };
        fs::write(target, listing)?;
        Ok(())
    }
}

fn write_leaf_module(
    base_dir: &Path,
    module_name: &str,
    original_name: &str,
    artifacts: &[InterfaceArtifact],
    category: ModuleCategory,
) -> Result<()> {
    let mut items: Vec<Item> = Vec::new();
    let node_label = if original_name.is_empty() {
        module_name.to_string()
    } else {
        original_name.to_string()
    };
    for artifact in artifacts {
        let file =
            parse_file(&artifact.code_output).map_err(|source| Error::NodeModuleParseError {
                node: node_label.clone(),
                source,
            })?;
        items.extend(file.items);
    }

    let mut attrs: Vec<Attribute> = Vec::new();
    if !original_name.is_empty() {
        let doc_comment = format!(
            "Generated {} interfaces for `{}`.",
            category.doc_label(),
            original_name
        );
        attrs.push(parse_quote!(#![doc = #doc_comment]));
    }
    let rendered = render_module_file(attrs, items);

    fs::write(base_dir.join(format!("{module_name}.rs")), rendered)?;
    Ok(())
}

fn render_module_file(attrs: Vec<Attribute>, items: Vec<Item>) -> String {
    let mut output = String::new();

    if !attrs.is_empty() {
        let attr_file = File {
            shebang: None,
            frontmatter: None,
            attrs,
            items: Vec::new(),
        };
        let rendered_attrs = prettyplease::unparse(&attr_file);
        output.push_str(rendered_attrs.trim_end_matches('\n'));
        output.push('\n');
    }

    let mut items_iter = items.into_iter().peekable();
    while let Some(item) = items_iter.next() {
        let item_file = File {
            shebang: None,
            frontmatter: None,
            attrs: Vec::new(),
            items: vec![item],
        };
        let rendered_item = prettyplease::unparse(&item_file);
        output.push_str(rendered_item.trim_end_matches('\n'));
        output.push('\n');

        if items_iter.peek().is_some() {
            output.push('\n');
        }
    }

    if !output.ends_with('\n') {
        output.push('\n');
    }

    output
}

pub(super) fn sanitize_rust_module_name(raw: &str) -> String {
    rust_identifier_or(raw, "node")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn sanitize_module_name_escapes_rust_keywords() {
        assert_eq!(sanitize_rust_module_name("mod"), "mod_");
        assert_eq!(sanitize_rust_module_name("type"), "type_");
    }

    #[test]
    fn sanitize_module_name_falls_back_to_node_when_nothing_survives() {
        assert_eq!(sanitize_rust_module_name(""), "node");
        assert_eq!(sanitize_rust_module_name("  -- "), "node");
    }

    #[test]
    fn sanitize_module_name_snake_cases_and_guards_a_leading_digit() {
        assert_eq!(sanitize_rust_module_name("Video-Stream"), "video_stream");
        assert_eq!(sanitize_rust_module_name("9lives"), "_9lives");
    }

    #[test]
    fn flatten_vendored_path_points_each_vendored_crate_at_its_flat_sibling() {
        let cases = [
            ("../peppylib", Some("../peppylib")),
            (
                "../peppy-messaging-interface",
                Some("../peppy-messaging-interface"),
            ),
            (
                "../../peppy-shared/peppy-config-model",
                Some("../peppy-config-model"),
            ),
            ("../core-node-api", Some("../core-node-api")),
            ("build-helpers", Some("../build-helpers")),
            ("../peppy-codec", Some("../peppy-codec")),
            ("../peppy-mcp-catalog", Some("../peppy-mcp-catalog")),
            ("../peppylib-rs", Some("../peppylib")),
            ("../some-other-crate", None),
        ];
        for (path, expected) in cases {
            assert_eq!(
                flatten_vendored_path(path).as_deref(),
                expected,
                "path {path}"
            );
        }
    }

    /// A node libs directory where a stale real directory and a symlink to
    /// somewhere else stand in the place of two vendored crates.
    fn node_libs_dir_with_stale_entries(root: &Path) -> PathBuf {
        let node_libs_dir = root.join("node").join("libs");
        fs::create_dir_all(node_libs_dir.join("peppylib").join("stale")).unwrap();
        symlink_dir(root, &node_libs_dir.join("build-helpers")).unwrap();
        node_libs_dir
    }

    #[test]
    fn symlink_deploy_links_every_vendored_crate_to_the_shared_cache() {
        let root = tempfile::TempDir::new().unwrap();
        let peppy_dirs = daemon_config::consts::PeppyDirs::new(root.path().join("peppy"));
        let node_libs_dir = node_libs_dir_with_stale_entries(root.path());

        // The second deploy finds every link already in place.
        for _ in 0..2 {
            deploy_rust_crates_to_shared_cache(
                &node_libs_dir,
                &peppy_dirs,
                CrateDeployMode::Symlink,
                CodecApi::Asked,
                None,
            )
            .unwrap();
        }

        let cache_dir = peppy_dirs.rust_libs_cache_dir(&vendored_crates_cache_key(None));
        for vendored in &VENDORED_CRATES {
            let dest = node_libs_dir.join(vendored.dir_name);
            assert_eq!(
                fs::read_link(&dest).unwrap(),
                cache_dir.join(vendored.dir_name)
            );
            assert!(dest.join("Cargo.toml").is_file(), "{}", vendored.dir_name);
        }
    }

    #[test]
    fn copy_deploy_replaces_links_and_directories_with_copies() {
        let root = tempfile::TempDir::new().unwrap();
        let peppy_dirs = daemon_config::consts::PeppyDirs::new(root.path().join("peppy"));
        let node_libs_dir = node_libs_dir_with_stale_entries(root.path());

        deploy_rust_crates_to_shared_cache(
            &node_libs_dir,
            &peppy_dirs,
            CrateDeployMode::Copy,
            CodecApi::Asked,
            None,
        )
        .unwrap();

        for vendored in &VENDORED_CRATES {
            let dest = node_libs_dir.join(vendored.dir_name);
            let meta = dest.symlink_metadata().unwrap();
            assert!(meta.is_dir(), "{} is a real directory", vendored.dir_name);
            assert!(dest.join("Cargo.toml").is_file(), "{}", vendored.dir_name);
        }
        assert!(!node_libs_dir.join("peppylib").join("stale").exists());
    }

    /// Only a node that asks for the codec API gets the codec crates, and a
    /// node that stops asking loses the copies of an earlier generation.
    #[test]
    fn the_codec_crates_reach_only_a_node_that_asks_for_the_codec_api() {
        let root = tempfile::TempDir::new().unwrap();
        let peppy_dirs = daemon_config::consts::PeppyDirs::new(root.path().join("peppy"));
        let node_libs_dir = root.path().join("node").join("libs");
        fs::create_dir_all(&node_libs_dir).unwrap();
        let codec_crates = ["peppy-codec", "peppy-mcp-catalog"];

        for deploy_mode in [CrateDeployMode::Symlink, CrateDeployMode::Copy] {
            deploy_rust_crates_to_shared_cache(
                &node_libs_dir,
                &peppy_dirs,
                deploy_mode,
                CodecApi::Asked,
                None,
            )
            .unwrap();
            for name in codec_crates {
                assert!(
                    node_libs_dir.join(name).join("Cargo.toml").is_file(),
                    "{name}"
                );
            }
            let codec_manifest =
                fs::read_to_string(node_libs_dir.join("peppy-codec").join("Cargo.toml")).unwrap();
            assert!(!codec_manifest.contains("[[bench]]"), "{codec_manifest}");
            assert!(
                !node_libs_dir.join("peppy-codec").join("tests").exists(),
                "the tests of the codec stay out of a node"
            );

            deploy_rust_crates_to_shared_cache(
                &node_libs_dir,
                &peppy_dirs,
                deploy_mode,
                CodecApi::NotAsked,
                None,
            )
            .unwrap();
            for name in codec_crates {
                assert!(
                    node_libs_dir.join(name).symlink_metadata().is_err(),
                    "{name} stays after the node stops asking"
                );
            }
            assert!(node_libs_dir.join("peppylib").join("Cargo.toml").is_file());
        }
    }

    const TEST_METADATA: WorkspacePackageMetadata = WorkspacePackageMetadata {
        version: "1.2.3",
        edition: "2024",
        rust_version: "1.90",
        license: "Apache-2.0",
    };

    /// Writes `manifest` to a temporary `Cargo.toml`, localizes it with
    /// [`TEST_METADATA`] and returns the resulting document.
    fn localized_manifest(manifest: &str) -> DocumentMut {
        let dir = tempfile::TempDir::new().unwrap();
        let cargo_toml = dir.path().join("Cargo.toml");
        fs::write(&cargo_toml, manifest).unwrap();
        localize_cargo_toml(&cargo_toml, &TEST_METADATA, None).unwrap();
        fs::read_to_string(&cargo_toml).unwrap().parse().unwrap()
    }

    /// The `[package]` table of [`localized_manifest`].
    fn localized_package(manifest: &str) -> toml_edit::Table {
        localized_manifest(manifest)["package"]
            .as_table()
            .unwrap()
            .clone()
    }

    #[test]
    fn localize_cargo_toml_resolves_workspace_inherited_package_fields() {
        let package = localized_package(
            "[package]\n\
             name = \"core-node-api\"\n\
             version.workspace = true\n\
             authors.workspace = true\n\
             edition.workspace = true\n\
             rust-version.workspace = true\n\
             license.workspace = true\n",
        );

        assert_eq!(package["version"].as_str(), Some("1.2.3"));
        assert_eq!(package["edition"].as_str(), Some("2024"));
        assert_eq!(package["rust-version"].as_str(), Some("1.90"));
        assert_eq!(package["license"].as_str(), Some("Apache-2.0"));
        assert!(package.get("authors").is_none());
    }

    #[test]
    fn localize_cargo_toml_resolves_inline_table_workspace_inheritance() {
        let package = localized_package(
            "[package]\n\
             name = \"core-node-api\"\n\
             version = { workspace = true }\n\
             authors = { workspace = true }\n\
             edition = { workspace = true }\n\
             rust-version = { workspace = true }\n\
             license = { workspace = true }\n",
        );

        assert_eq!(package["version"].as_str(), Some("1.2.3"));
        assert_eq!(package["edition"].as_str(), Some("2024"));
        assert_eq!(package["rust-version"].as_str(), Some("1.90"));
        assert_eq!(package["license"].as_str(), Some("Apache-2.0"));
        assert!(package.get("authors").is_none());
    }

    #[test]
    fn localize_cargo_toml_keeps_concrete_package_fields() {
        let package = localized_package(
            "[package]\n\
             name = \"core-node-api\"\n\
             version = \"0.1.0\"\n\
             authors = [\"Peppy\"]\n\
             edition = \"2021\"\n\
             rust-version = \"1.85\"\n\
             license = \"MIT\"\n",
        );

        assert_eq!(package["version"].as_str(), Some("0.1.0"));
        assert_eq!(package["edition"].as_str(), Some("2021"));
        assert_eq!(package["rust-version"].as_str(), Some("1.85"));
        assert_eq!(package["license"].as_str(), Some("MIT"));
        assert_eq!(
            package["authors"]
                .as_array()
                .and_then(|authors| authors.get(0)?.as_str()),
            Some("Peppy")
        );
    }

    /// Adds to `taken` the dotted trail of every table of `value` that takes
    /// its content from a workspace (`workspace = true`). `trail` is the trail
    /// of `value` itself.
    fn collect_tables_taken_from_a_workspace(
        value: &toml::Value,
        trail: &mut Vec<String>,
        taken: &mut Vec<String>,
    ) {
        match value {
            toml::Value::Table(table) => {
                if table.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                    taken.push(trail.join("."));
                }
                for (key, nested) in table {
                    trail.push(key.clone());
                    collect_tables_taken_from_a_workspace(nested, trail, taken);
                    trail.pop();
                }
            }
            toml::Value::Array(entries) => {
                for entry in entries {
                    collect_tables_taken_from_a_workspace(entry, trail, taken);
                }
            }
            _ => {}
        }
    }

    /// The manifest of each vendored crate as `node init` and `node sync` give
    /// it to a node, each with the directory of its crate. `released_honez`
    /// is the honez of a release build, and `None` the build of any other
    /// peppy.
    fn vendored_manifests(released_honez: Option<&ReleasedHonez>) -> Vec<(PathBuf, toml::Table)> {
        let root = tempfile::TempDir::new().unwrap();
        let peppy_dirs = daemon_config::consts::PeppyDirs::new(root.path().join("peppy"));
        let node_libs_dir = root.path().join("node").join("libs");
        fs::create_dir_all(&node_libs_dir).unwrap();

        deploy_rust_crates_to_shared_cache(
            &node_libs_dir,
            &peppy_dirs,
            CrateDeployMode::Copy,
            CodecApi::Asked,
            released_honez,
        )
        .unwrap();

        VENDORED_CRATES
            .iter()
            .map(|vendored| {
                let manifest_path = node_libs_dir.join(vendored.dir_name).join("Cargo.toml");
                let manifest = fs::read_to_string(&manifest_path).unwrap().parse().unwrap();
                (PathBuf::from(vendored.dir_name), manifest)
            })
            .collect()
    }

    /// A vendored crate is a dependency of a node and has no workspace above
    /// it, and cargo refuses a manifest that takes a value from a workspace
    /// it cannot find. So the manifest of each vendored crate takes none.
    #[test]
    fn no_vendored_manifest_takes_a_value_from_a_workspace() {
        for (crate_dir, manifest) in vendored_manifests(None) {
            let mut taken = Vec::new();
            collect_tables_taken_from_a_workspace(
                &toml::Value::Table(manifest),
                &mut Vec::new(),
                &mut taken,
            );
            assert!(
                taken.is_empty(),
                "the vendored {} takes {taken:?} from a workspace",
                crate_dir.display()
            );
        }
    }

    /// The repository of honez for the shared crates: the fork of Peppy.
    const HONEZ_FORK: &str = "https://github.com/Peppy-bot/honez";

    /// Each honez dependency of `manifest` (`dependencies`, `build-dependencies`
    /// and their target-specific tables), as its trail and its value.
    fn honez_dependencies(manifest: &toml::Table) -> Vec<(String, toml::Value)> {
        let mut tables: Vec<(String, &toml::Table)> = Vec::new();
        for kind in ["dependencies", "build-dependencies"] {
            if let Some(table) = manifest.get(kind).and_then(toml::Value::as_table) {
                tables.push((kind.to_string(), table));
            }
        }
        for (target, spec) in manifest
            .get("target")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            for kind in ["dependencies", "build-dependencies"] {
                if let Some(table) = spec.get(kind).and_then(toml::Value::as_table) {
                    tables.push((format!("target.{target}.{kind}"), table));
                }
            }
        }
        tables
            .into_iter()
            .flat_map(|(trail, table)| {
                table.iter().filter_map(move |(name, dependency)| {
                    let package = dependency
                        .get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(name);
                    (package == "honez" || package.starts_with("honez-"))
                        .then(|| (format!("{trail}.{name}"), dependency.clone()))
                })
            })
            .collect()
    }

    /// The reference of the fork that `dependency` names: its one key among
    /// `branch`, `tag` and `rev`, with its value. `None` for anything else:
    /// another repository, no reference or two, a version of the registry.
    fn fork_reference_of(dependency: &toml::Value) -> Option<(&str, &str)> {
        let dependency = dependency.as_table()?;
        if dependency.get("git").and_then(toml::Value::as_str) != Some(HONEZ_FORK) {
            return None;
        }
        let mut references = ["branch", "tag", "rev"].into_iter().filter_map(|key| {
            let name = dependency.get(key).and_then(toml::Value::as_str)?;
            Some((key, name))
        });
        match (references.next(), references.next()) {
            (Some(reference), None) => Some(reference),
            _ => None,
        }
    }

    #[test]
    fn only_one_reference_of_the_fork_names_a_reference() {
        let dependency = |toml: &str| toml::Value::Table(toml.parse().expect("a dependency table"));
        assert_eq!(
            fork_reference_of(&dependency(&format!(
                "git = \"{HONEZ_FORK}\"\nbranch = \"main\"\noptional = true"
            ))),
            Some(("branch", "main"))
        );
        assert_eq!(
            fork_reference_of(&dependency(&format!(
                "git = \"{HONEZ_FORK}\"\ntag = \"peppy-release/v0.43.0\""
            ))),
            Some(("tag", "peppy-release/v0.43.0"))
        );
        for other in [
            format!("git = \"{HONEZ_FORK}\"\ntag = \"peppy-release/v0.43.0\"\nbranch = \"main\""),
            format!("git = \"{HONEZ_FORK}\""),
            "git = \"https://github.com/eclipse-zenoh/zenoh\"\nbranch = \"main\"".to_string(),
            "version = \"=1.10.2\"".to_string(),
        ] {
            assert_eq!(fork_reference_of(&dependency(&other)), None, "{other}");
        }
        assert_eq!(
            fork_reference_of(&toml::Value::String("1.10.2".to_string())),
            None
        );
    }

    /// Requires each honez dependency of the vendored crates of a build to
    /// name `expected`, a reference of the fork, and pmi to have one.
    fn assert_every_vendored_honez_dependency_names(
        released_honez: Option<&ReleasedHonez>,
        expected: (&str, &str),
    ) {
        let mut named = BTreeMap::new();
        for (crate_dir, manifest) in vendored_manifests(released_honez) {
            for (trail, dependency) in honez_dependencies(&manifest) {
                let reference = fork_reference_of(&dependency)
                    .map(|(key, name)| (key.to_string(), name.to_string()));
                named.insert(format!("{}: {trail}", crate_dir.display()), reference);
            }
        }
        assert!(
            named
                .keys()
                .any(|at| at.starts_with("peppy-messaging-interface:")),
            "pmi has a honez dependency, so this check reads the vendored manifests: {named:?}"
        );
        let expected = Some((expected.0.to_string(), expected.1.to_string()));
        let others: Vec<_> = named
            .iter()
            .filter(|(_, reference)| **reference != expected)
            .collect();
        assert!(
            others.is_empty(),
            "each honez dependency of a vendored crate names {expected:?} of {HONEZ_FORK}, \
             so that one honez build serves a node: {others:?}"
        );
    }

    /// A node of a release resolves the honez of its vendored crates at its
    /// first build, and again at the build after a `node sync` that gives it
    /// new ones. The release puts its tag on the honez commit that it is
    /// built from, and a tag of a release never moves, so the node gets the
    /// honez of its peppy, which its daemon and honezd run. A branch gives
    /// the commit that the branch holds at that build.
    #[test]
    fn every_vendored_honez_dependency_of_a_release_names_the_tag_of_the_release() {
        let honez = super::super::honez_source::tests::released_from_this_build("v0.43.0");
        assert_every_vendored_honez_dependency_names(
            Some(&honez),
            ("tag", "peppy-release/v0.43.0"),
        );
    }

    /// A build that is no release has no tag in the honez repository: its
    /// nodes take the branch that the manifests of this repository name, and
    /// cargo holds the commit in the lockfile of each node.
    #[test]
    fn every_vendored_honez_dependency_of_a_build_that_is_no_release_names_the_branch_main() {
        assert_every_vendored_honez_dependency_names(None, ("branch", "main"));
    }

    /// Two builds that give their nodes different manifests deploy them to
    /// different directories of the shared cache.
    #[test]
    fn the_vendored_crates_of_each_release_have_their_own_cache() {
        let release = super::super::honez_source::tests::released_from_this_build("v0.43.0");
        let next_release = super::super::honez_source::tests::released_from_this_build("v0.43.1");
        let keys = [
            vendored_crates_cache_key(None),
            vendored_crates_cache_key(Some(&release)),
            vendored_crates_cache_key(Some(&next_release)),
        ];
        let distinct: std::collections::BTreeSet<&String> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len(), "{keys:?}");
        assert_eq!(keys[1], vendored_crates_cache_key(Some(&release)));
    }

    #[test]
    fn localize_cargo_toml_drops_the_lint_table() {
        for lints in [
            "[lints]\nworkspace = true\n",
            "[lints.rust]\nunsafe_code = \"forbid\"\n",
        ] {
            let doc = localized_manifest(&format!(
                "[package]\nname = \"core-node-api\"\nversion = \"0.1.0\"\n\n{lints}"
            ));

            assert!(doc.get("lints").is_none(), "{lints}");
            assert_eq!(doc["package"]["name"].as_str(), Some("core-node-api"));
        }
    }

    /// The vendored manifest of a crate has no `[lints]` table, and a table
    /// leaves a manifest together with the comment above it. A comment above
    /// the `[lints]` table of a crate of `peppy-shared` would thus not reach
    /// the node that vendors the crate.
    #[test]
    fn no_shared_crate_holds_a_comment_above_its_lint_table() {
        let shared = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../peppy-shared");
        let mut lint_tables = 0;
        for entry in fs::read_dir(&shared).unwrap() {
            let manifest_path = entry.unwrap().path().join("Cargo.toml");
            let Ok(manifest) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let manifest: DocumentMut = manifest.parse().unwrap();
            let Some(lints) = manifest.get("lints").and_then(toml_edit::Item::as_table) else {
                continue;
            };
            let above = lints
                .decor()
                .prefix()
                .and_then(toml_edit::RawString::as_str)
                .unwrap_or_default();
            assert!(
                !above.contains('#'),
                "{} holds a comment above [lints]:\n{above}",
                manifest_path.display()
            );
            lint_tables += 1;
        }
        assert!(
            lint_tables > 0,
            "no crate of {} has a lint table",
            shared.display()
        );
    }

    /// The lints of the tool `tool` (`rust` or `clippy`) that the
    /// `[workspace.lints]` table of the manifest at `manifest_path` sets, each
    /// with its value as text. `[workspace.lints]` itself holds no key of its
    /// own, so its text is empty: the lints are in its table of each tool.
    fn workspace_lints(manifest_path: &Path, tool: &str) -> BTreeMap<String, String> {
        let manifest: DocumentMut = fs::read_to_string(manifest_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", manifest_path.display()))
            .parse()
            .unwrap_or_else(|error| panic!("parse {}: {error}", manifest_path.display()));
        let lints = manifest["workspace"]["lints"][tool]
            .as_table()
            .unwrap_or_else(|| {
                panic!(
                    "{} has no [workspace.lints.{tool}] table",
                    manifest_path.display()
                )
            });
        assert!(
            !lints.is_empty(),
            "[workspace.lints.{tool}] of {} sets no lint",
            manifest_path.display()
        );
        lints
            .iter()
            .map(|(lint, level)| (lint.to_owned(), level.to_string().trim().to_owned()))
            .collect()
    }

    /// A vendored crate takes its `rust-version` and its `license` from this
    /// workspace, and the sealed `peppy-shared` workspace cannot inherit a
    /// table of this one, so the two manifests repeat the compiler they need,
    /// the license they are under and the lints they hold their members to.
    /// The clippy configuration of the two is the same file twice, for the
    /// same reason.
    #[test]
    fn the_sealed_workspace_declares_the_rust_version_the_license_and_the_lints_of_this_one() {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let own = repository.join("Cargo.toml");
        let sealed = repository.join("peppy-shared/Cargo.toml");
        assert_eq!(
            fs::read_to_string(repository.join("peppy-shared/clippy.toml")).unwrap(),
            fs::read_to_string(repository.join("clippy.toml")).unwrap()
        );

        let sealed_manifest: DocumentMut = fs::read_to_string(&sealed).unwrap().parse().unwrap();
        let sealed_package = &sealed_manifest["workspace"]["package"];
        let embedded = WorkspacePackageMetadata::embedded();
        assert_eq!(
            sealed_package["rust-version"].as_str(),
            Some(embedded.rust_version)
        );
        assert_eq!(sealed_package["license"].as_str(), Some(embedded.license));
        for tool in ["rust", "clippy"] {
            assert_eq!(
                workspace_lints(&sealed, tool),
                workspace_lints(&own, tool),
                "[workspace.lints.{tool}]"
            );
        }
    }

    #[test]
    fn localize_cargo_toml_flattens_vendored_paths_and_strips_dev_dependencies() {
        let doc = localized_manifest(
            r#"
            [package]
            name = "core-node-api"
            version = "0.1.0"

            [dependencies]
            peppy-config-model = { path = "../../peppy-shared/peppy-config-model", features = ["schema"] }
            peppylib = { package = "peppylib-rs", path = "../peppylib-rs" }
            serde = "1"

            [dependencies.peppy-messaging-interface]
            path = "../../peppy-shared/peppy-messaging-interface"

            [build-dependencies]
            build-helpers = { path = "build-helpers" }

            [dev-dependencies]
            peppylib = { path = "../../peppy-shared/peppylib" }

            [target.'cfg(unix)'.dependencies]
            libc = "0.2"

            [target.'cfg(unix)'.dev-dependencies]
            tempfile = "3"
            "#,
        );

        let dependencies = &doc["dependencies"];
        assert_eq!(
            dependencies["peppy-config-model"]["path"].as_str(),
            Some("../peppy-config-model")
        );
        assert_eq!(
            dependencies["peppy-config-model"]["features"]
                .as_array()
                .map(toml_edit::Array::len),
            Some(1)
        );
        assert_eq!(dependencies["serde"].as_str(), Some("1"));
        assert_eq!(
            dependencies["peppylib"]["path"].as_str(),
            Some("../peppylib")
        );
        assert_eq!(
            dependencies["peppylib"]["package"].as_str(),
            Some("peppylib"),
            "the vendored layout names the package of peppylib-rs `peppylib`"
        );
        assert_eq!(
            dependencies["peppy-messaging-interface"]["path"].as_str(),
            Some("../peppy-messaging-interface")
        );
        assert_eq!(
            doc["build-dependencies"]["build-helpers"]["path"].as_str(),
            Some("../build-helpers")
        );
        assert!(doc.get("dev-dependencies").is_none());
        let unix_target = &doc["target"]["cfg(unix)"];
        assert_eq!(unix_target["dependencies"]["libc"].as_str(), Some("0.2"));
        assert!(unix_target.get("dev-dependencies").is_none());
    }
}
