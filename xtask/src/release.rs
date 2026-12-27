//! The typed description of a `flycod` release.
//!
//! Everything the publish is allowed to do is spelled out here: which
//! architectures exist, where the objects they produce come from, the exact
//! bytes of a checksum file, and the exact argument vector of every external
//! program the publish runs. Nothing in this module performs I/O, so all of
//! it is assertable in unit tests — which is the point: the published names
//! must be the ones the control plane serves, and the commands must equal
//! the ones the deploy notes document.
//!
//! The names themselves are not declared here. They come from
//! [`flyco_core::release`], the one table `flyco_api::releases` allowlists
//! from as well, so a publisher that grew an object the control plane does
//! not serve cannot exist. What this module adds is how each object is
//! produced: two cross-compiles, two checksum lines, and three files copied
//! verbatim out of the repository.

use std::{
    borrow::Cow,
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

use askama::Template;
use flyco_core::release::{ASSET_COUNT, BINARY_COUNT, PublishedBinary, PublishedObject};
use sha2::{Digest as _, Sha256};

/// The R2 bucket the control plane serves `releases/` out of.
///
/// One bucket, declared once in `api/Skyzen.toml` as the
/// `TRANSCRIPTS` binding: the Worker reads release objects through the same
/// storage service it writes transcripts to.
pub const BUCKET: &str = "flyco-transcripts";

/// glibc version the published binaries are pinned to.
///
/// 2.31 is Ubuntu 20.04's, the oldest base image flyco provisions, and
/// `cargo zigbuild` links against exactly that version rather than the build
/// machine's — which is what makes one binary run on every session VM.
const GLIBC: &str = "2.31";

/// Cargo package that owns the daemon binary.
const PACKAGE: &str = "flyco-daemon";

/// The binary target `cargo zigbuild` is asked for.
const BINARY: &str = "flycod";

/// Where the repository keeps the installer assets, relative to the workspace
/// root.
///
/// They live beside the code that publishes them because the publish is the
/// only thing that reads them. `/install/{artifact}` is answered from the
/// bucket — the embedded PWA never serves these two — so a second copy under
/// `frontend/public/` could only drift from the binaries it installs.
pub const ASSET_DIR: [&str; 2] = ["xtask", "install"];

/// One Linux CPU architecture `flycod` is published for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Architecture {
    /// CLI name of the architecture (`x86_64` or `aarch64`).
    pub name: &'static str,
    /// Docker `TARGETARCH` / platform segment (`amd64` or `arm64`).
    pub docker_arch: &'static str,
    /// The binary and checksum this architecture contributes, named by the
    /// same table the control plane serves from.
    pub published: PublishedBinary,
    /// Rust target triple, without the glibc pin.
    pub triple: &'static str,
}

/// Every architecture a release covers.
///
/// One entry per [`flyco_core::release::BINARIES`] entry, since an
/// architecture with no published binary has nothing to build and a binary
/// with no architecture here would never be produced.
pub const ARCHITECTURES: [Architecture; BINARY_COUNT] = [
    Architecture {
        name: "x86_64",
        docker_arch: "amd64",
        published: flyco_core::release::X86_64,
        triple: "x86_64-unknown-linux-gnu",
    },
    Architecture {
        name: "aarch64",
        docker_arch: "arm64",
        published: flyco_core::release::AARCH64,
        triple: "aarch64-unknown-linux-gnu",
    },
];

impl Architecture {
    /// The `--target` value passed to `cargo zigbuild`: the triple plus the
    /// glibc version to link against.
    #[must_use]
    pub fn zig_target(self) -> String {
        format!("{}.{GLIBC}", self.triple)
    }

    /// Where cargo writes the cross-compiled binary.
    ///
    /// zigbuild strips the glibc suffix before handing the target to cargo,
    /// so the output directory is named by the bare triple.
    #[must_use]
    pub fn built_binary(self, target_dir: &Path) -> PathBuf {
        target_dir.join(self.triple).join("release").join(BINARY)
    }

    /// Docker `--platform` argument for this architecture.
    #[must_use]
    pub fn docker_platform(self) -> String {
        format!("linux/{}", self.docker_arch)
    }

    /// Path inside the staging directory where the Containerfile copies this
    /// architecture's `flycod` binary from.
    #[must_use]
    pub fn image_bin_path(self, stage_dir: &Path) -> PathBuf {
        stage_dir
            .join(IMAGE_BIN_DIR)
            .join(self.docker_arch)
            .join(BINARY)
    }

    /// Directory `Invocation::may_build` drops this architecture's built
    /// `may-linux-<uname>.xz` archive into, indexed by Docker `TARGETARCH`
    /// the way [`IMAGE_BIN_DIR`] is so the final stage's bind mount reads
    /// the one for the platform being built.
    #[must_use]
    pub fn may_bin_dir(self, stage_dir: &Path) -> PathBuf {
        stage_dir.join(MAY_BIN_DIR).join(self.docker_arch)
    }

    /// The archive `may_build` leaves in [`Architecture::may_bin_dir`], named
    /// after the published object it becomes.
    #[must_use]
    pub fn may_archive_path(self, stage_dir: &Path) -> PathBuf {
        self.may_bin_dir(stage_dir)
            .join(self.published.may_archive.name)
    }

    /// Registry cache reference for this architecture's May build stage,
    /// kept apart from the session image's own layer cache.
    #[must_use]
    pub fn may_cache_ref(self) -> String {
        format!(
            "{}:may-buildcache-{}",
            flyco_core::release::SESSION_IMAGE,
            self.docker_arch
        )
    }

    /// Registry cache reference for this architecture's `BuildKit` layer cache.
    #[must_use]
    pub fn image_cache_ref(self) -> String {
        format!(
            "{}:buildcache-{}",
            flyco_core::release::SESSION_IMAGE,
            self.docker_arch
        )
    }

    /// Path inside the staging directory where `docker buildx build
    /// --metadata-file` writes its JSON output.
    #[must_use]
    pub fn image_metadata_file(self, stage_dir: &Path) -> PathBuf {
        stage_dir.join(format!("image-metadata-{}.json", self.docker_arch))
    }

    /// Path inside the staging directory where the per-arch build records the
    /// pushed image digest (`sha256:...`) for the finalize job.
    #[must_use]
    pub fn image_digest_file(self, stage_dir: &Path) -> PathBuf {
        stage_dir.join(format!("image-digest-{}.txt", self.docker_arch))
    }
}

impl fmt::Display for Architecture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name)
    }
}

/// A `--arch` value naming no Linux architecture flyco publishes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown architecture {given:?}; flyco publishes {known}")]
pub struct UnknownArchitecture {
    /// What the operator asked for.
    given: String,
    /// The architectures that do exist.
    known: String,
}

impl FromStr for Architecture {
    type Err = UnknownArchitecture;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        ARCHITECTURES
            .into_iter()
            .find(|arch| arch.name == value || arch.docker_arch == value)
            .ok_or_else(|| UnknownArchitecture {
                given: value.to_owned(),
                known: ARCHITECTURES
                    .iter()
                    .map(|arch| arch.name)
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    }
}

/// A release channel: one prefix in the bucket and the origin serving it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    /// Prefix segment under `releases/` in the bucket.
    pub name: &'static str,
    /// Origin the installer downloads this channel's artifacts from, and the
    /// deployment whose wire protocol version the publish is coupled to.
    pub origin: &'static str,
}

/// Every channel that exists.
///
/// One, for now: `api/src/releases.rs` serves `releases/dev` and
/// nothing else, so publishing to a prefix the Worker does not read would
/// upload objects no machine can fetch.
pub const CHANNELS: [Channel; 1] = [Channel {
    name: "dev",
    origin: "https://dev.flyco.dev",
}];

impl Channel {
    /// Object key in the bucket.
    ///
    /// The daemon objects key under the wire protocol version they speak —
    /// `releases/dev/wire-18/flycod-linux-x86_64` — so the daemon a machine's
    /// installer is handed is always the one this control plane accepts at
    /// attach, and publishing one protocol never overwrites what another
    /// serves (issue #382).
    #[must_use]
    pub fn key(self, object: &PublishedObject) -> String {
        format!("releases/{}/{}", self.name, object.storage_key())
    }

    /// Bucket-qualified key, the form `wrangler r2 object` addresses.
    #[must_use]
    pub fn bucket_key(self, object: &PublishedObject) -> String {
        format!("{BUCKET}/{}", self.key(object))
    }

    /// Content-addressed object key in the bucket for a versioned binary.
    #[must_use]
    pub fn digest_key(self, object: &PublishedObject, sha256: &str) -> String {
        format!(
            "releases/{}/{}",
            self.name,
            object.versioned_digest_key(sha256)
        )
    }

    /// Bucket-qualified content-addressed key for `wrangler r2 object`.
    #[must_use]
    pub fn digest_bucket_key(self, object: &PublishedObject, sha256: &str) -> String {
        format!("{BUCKET}/{}", self.digest_key(object, sha256))
    }

    /// Directory the publish stages this channel's objects in.
    ///
    /// Everything uploaded is uploaded from here, so what a `--dry-run`
    /// leaves behind is byte for byte what a real publish would send.
    #[must_use]
    pub fn stage_dir(self, target_dir: &Path) -> PathBuf {
        target_dir.join("flycod-release").join(self.name)
    }

    /// Public URL `object` is served from once published, and the one the
    /// installer downloads it from.
    #[must_use]
    pub fn url(self, object: &str) -> String {
        format!("{}/install/{object}", self.origin)
    }

    /// URL a just-published object is read back through.
    ///
    /// The Worker serves release artifacts with `max-age=60`, so a plain
    /// fetch straight after an upload can be answered out of Cloudflare's
    /// cache with the previous release's bytes. The nonce is part of the
    /// cache key, so this reads what the bucket now holds.
    #[must_use]
    pub fn verification_url(self, object: &str, nonce: u128) -> String {
        format!("{}?published={nonce}", self.url(object))
    }

    /// Public URL reporting the wire protocol version this channel speaks.
    #[must_use]
    pub fn health_url(self) -> String {
        format!("{}/v1/healthz", self.origin)
    }

    /// The tags one publish puts on the session image: when `only_wire_tag`
    /// is true (during `--allow-wire-mismatch` before the new Worker deploys),
    /// only `:wire-<N>` is pushed so `:dev` and `:latest` continue serving the
    /// protocol the deployed Worker speaks.
    #[must_use]
    pub fn image_tags(self, wire_protocol_version: u32, only_wire_tag: bool) -> Vec<String> {
        let image = flyco_core::release::SESSION_IMAGE;
        if only_wire_tag {
            vec![format!("{image}:wire-{wire_protocol_version}")]
        } else {
            vec![
                format!("{image}:{}", self.name),
                format!("{image}:wire-{wire_protocol_version}"),
                format!("{image}:latest"),
            ]
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name)
    }
}

/// A `--channel` value naming no channel that exists.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown release channel {given:?}; flyco publishes {known}")]
pub struct UnknownChannel {
    /// What the operator asked for.
    given: String,
    /// The channels that do exist.
    known: String,
}

impl FromStr for Channel {
    type Err = UnknownChannel;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        CHANNELS
            .into_iter()
            .find(|channel| channel.name == value)
            .ok_or_else(|| UnknownChannel {
                given: value.to_owned(),
                known: CHANNELS
                    .iter()
                    .map(|channel| channel.name)
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    }
}

/// A `shasum -a 256` line.
///
/// The installer checks the downloaded binary with `sha256sum --check`, which
/// reads exactly `<hex>  <name>\n` — two spaces, binary mode's single space
/// plus its mode flag being absent — so the bytes are rendered from a
/// template rather than assembled by hand.
#[derive(Debug, Clone, PartialEq, Eq, Template)]
#[template(path = "sha256.txt", whitespace = "preserve")]
pub struct Checksum {
    /// Lowercase hex SHA-256 digest.
    pub digest: String,
    /// The object name the digest belongs to, as the installer downloads it.
    pub name: &'static str,
}

impl Checksum {
    /// Digests `bytes` as the checksum of the object called `name`.
    #[must_use]
    pub fn of(name: &'static str, bytes: &[u8]) -> Self {
        Self {
            digest: hex::encode(Sha256::digest(bytes)),
            name,
        }
    }
}

/// One object of a release: its published identity, and the staged file
/// holding the bytes that will be uploaded under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseObject {
    /// What the control plane serves this object as.
    pub published: PublishedObject,
    /// Staged file uploaded as that object.
    pub file: PathBuf,
}

impl ReleaseObject {
    /// The staged form of `published`, under its published name in
    /// `stage_dir`.
    #[must_use]
    pub fn staged(published: PublishedObject, stage_dir: &Path) -> Self {
        Self {
            published,
            file: stage_dir.join(published.name),
        }
    }

    /// Published name, which is also the last segment of its key.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.published.name
    }
}

/// Where the repository keeps the source of `asset`, the file a publish
/// copies into the staging directory unchanged.
#[must_use]
pub fn asset_source(workspace_root: &Path, asset: PublishedObject) -> PathBuf {
    let mut path = workspace_root.to_path_buf();
    path.extend(ASSET_DIR);
    path.push(asset.name);
    path
}

/// One binary and the checksum attesting it — the pair the installer
/// downloads together and refuses the machine without.
///
/// `flycod` and May travel as the same shape, so the checksum, staging,
/// upload and verification code is written once against this and each
/// architecture contributes two of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryPair {
    /// The `flycod-linux-<arch>` binary or `may-linux-<arch>.xz` archive.
    pub binary: ReleaseObject,
    /// Its `.sha256` file.
    pub checksum: ReleaseObject,
    /// The line that checksum file contains.
    pub line: Checksum,
}

impl BinaryPair {
    /// Names the pair `binary`/`checksum` publish under and where they are
    /// staged, given the binary's `bytes`.
    #[must_use]
    pub fn stage(
        binary: PublishedObject,
        checksum: PublishedObject,
        stage_dir: &Path,
        bytes: &[u8],
    ) -> Self {
        Self {
            binary: ReleaseObject::staged(binary, stage_dir),
            checksum: ReleaseObject::staged(checksum, stage_dir),
            line: Checksum::of(binary.name, bytes),
        }
    }

    /// Both objects, in upload order: the binary before the checksum that
    /// attests it, so a half-finished publish never advertises a digest for
    /// bytes that are not there yet.
    pub fn objects(&self) -> impl Iterator<Item = &ReleaseObject> {
        [&self.binary, &self.checksum].into_iter()
    }
}

/// What one architecture contributes to a release: `flycod` and May, each
/// with its checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchitectureArtifacts {
    /// The architecture these were built for.
    pub architecture: Architecture,
    /// The `flycod-linux-<arch>` pair.
    pub flycod: BinaryPair,
    /// The `may-linux-<arch>.xz` pair.
    pub may: BinaryPair,
}

impl ArchitectureArtifacts {
    /// Names every object `architecture` contributes and where they are
    /// staged, given the `flycod` binary's and the May archive's `bytes`.
    #[must_use]
    pub fn stage(
        architecture: Architecture,
        stage_dir: &Path,
        flycod_bytes: &[u8],
        may_bytes: &[u8],
    ) -> Self {
        let published = architecture.published;
        Self {
            architecture,
            flycod: BinaryPair::stage(
                published.binary,
                published.checksum,
                stage_dir,
                flycod_bytes,
            ),
            may: BinaryPair::stage(
                published.may_archive,
                published.may_checksum,
                stage_dir,
                may_bytes,
            ),
        }
    }

    /// Every object, in upload order: each binary before the checksum that
    /// attests it.
    pub fn objects(&self) -> impl Iterator<Item = &ReleaseObject> {
        self.flycod.objects().chain(self.may.objects())
    }
}

/// The complete set of objects one publish produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Channel the objects belong to.
    pub channel: Channel,
    /// One pair of objects per architecture — four objects, by construction.
    pub artifacts: [ArchitectureArtifacts; BINARY_COUNT],
    /// The installer and the two systemd units, copied out of the repository
    /// — three more objects, by construction, for seven in all.
    pub assets: [ReleaseObject; ASSET_COUNT],
}

impl Release {
    /// Every object of the release, in upload order: each architecture's
    /// binaries and checksums, then the two unit files, then the installer.
    ///
    /// The installer is last because it is the entry point cloud-init
    /// fetches: the object that makes a release live is the object published
    /// once everything it downloads is already there.
    pub fn objects(&self) -> impl Iterator<Item = &ReleaseObject> {
        self.artifacts
            .iter()
            .flat_map(ArchitectureArtifacts::objects)
            .chain(&self.assets)
    }

    /// Uploads every object of the release in order: each architecture's
    /// content-addressed binaries (`wire-<N>/<sha256>/<name>`), their mutable
    /// names, and their checksums, followed by the unit files and installer.
    #[must_use]
    pub fn upload_invocations(&self) -> Vec<(String, Invocation)> {
        let mut uploads = Vec::new();
        for artifact in &self.artifacts {
            for pair in [&artifact.flycod, &artifact.may] {
                let digest_key = self
                    .channel
                    .digest_key(&pair.binary.published, &pair.line.digest);
                uploads.push((
                    digest_key,
                    Invocation::upload_digest(self.channel, &pair.binary, &pair.line.digest),
                ));
                for object in pair.objects() {
                    uploads.push((
                        self.channel.key(&object.published),
                        Invocation::upload(self.channel, object),
                    ));
                }
            }
        }
        for asset in &self.assets {
            uploads.push((
                self.channel.key(&asset.published),
                Invocation::upload(self.channel, asset),
            ));
        }
        uploads
    }

    /// The objects a finished publish reads back through `/install/`.
    ///
    /// Everything but the binaries themselves, which are tens of megabytes
    /// and are attested by the checksum objects that are read back.
    pub fn verified_objects(&self) -> impl Iterator<Item = &ReleaseObject> {
        self.artifacts
            .iter()
            .flat_map(|artifact| [&artifact.flycod.checksum, &artifact.may.checksum])
            .chain(&self.assets)
    }
}

/// Subdirectory inside the staging directory holding per-architecture binaries
/// indexed by Docker `TARGETARCH` (`image-bin/amd64/flycod`, `image-bin/arm64/flycod`).
pub const IMAGE_BIN_DIR: &str = "image-bin";

/// Subdirectory inside the staging directory holding the per-architecture May
/// archives `may_build` drops, indexed by Docker `TARGETARCH`
/// (`may-bin/amd64/may-linux-x86_64.xz`, `may-bin/arm64/may-linux-aarch64.xz`):
/// the final stage bind-mounts them so the image carries the exact bytes the
/// publish uploads — a build cannot download what R2 does not have yet.
pub const MAY_BIN_DIR: &str = "may-bin";

/// The May source revision the publish builds, pinned to a full commit hash
/// the Containerfile verifies after `git fetch`.
pub const MAY_COMMIT: &str = "09276ebb284b8d0a34655f5979dcce04aaf5024f";

/// The Containerfile of the session image, staged beside the binaries.
pub const CONTAINERFILE: &str = "Containerfile";

/// The image's entrypoint script, staged beside the binaries.
pub const ENTRYPOINT: &str = "flyco-session";

/// Where the two image sources live in the repository.
pub const IMAGE_DIR: [&str; 2] = ["xtask", "image"];

/// The Docker platform name of the machine running the publish, for the
/// single-architecture image a dry run loads locally.
#[must_use]
pub const fn host_platform() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    }
}

/// An external program and its argument vector.
///
/// Every argument is one element and the program is executed directly: no
/// shell parses any of this, so a staging path containing a space is one
/// argument and a bucket key can never be re-split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// Program to execute, resolved on `PATH`.
    pub program: &'static str,
    /// Arguments, already split.
    pub args: Vec<String>,
}

impl Invocation {
    /// `cargo zigbuild --release -p flyco-daemon --bin flycod --target <a> [--target <b>]`
    ///
    /// Builds `flycod` for the requested Linux architectures with the pinned
    /// glibc version.
    #[must_use]
    pub fn zigbuild_for(architectures: &[Architecture]) -> Self {
        let mut args = vec![
            "zigbuild".to_owned(),
            "--release".to_owned(),
            "-p".to_owned(),
            PACKAGE.to_owned(),
            "--bin".to_owned(),
            BINARY.to_owned(),
        ];
        for architecture in architectures {
            args.push("--target".to_owned());
            args.push(architecture.zig_target());
        }
        Self {
            program: "cargo",
            args,
        }
    }

    /// `cargo zigbuild --release -p flyco-daemon --bin flycod --target <a> --target <b>`
    ///
    /// One invocation for both architectures: zigbuild accepts repeated
    /// `--target`, and cargo then shares one dependency graph between them.
    #[must_use]
    pub fn zigbuild() -> Self {
        Self::zigbuild_for(&ARCHITECTURES)
    }

    /// `wrangler r2 object put <bucket>/<key> --file <path> --content-type <type> --remote`
    ///
    /// `--remote` is required: without it wrangler writes to the local
    /// simulator's bucket and the publish would report success having
    /// uploaded nothing. `--content-type` stores the same media type the
    /// control plane serves the object with, so the bucket and the Worker
    /// describe an object the same way.
    #[must_use]
    pub fn upload(channel: Channel, object: &ReleaseObject) -> Self {
        Self::upload_to_key(channel.bucket_key(&object.published), object)
    }

    /// Uploads a versioned binary under its content-addressed SHA-256 key so
    /// installers fetching `?sha256=<digest>` never see edge-cache skew.
    #[must_use]
    pub fn upload_digest(channel: Channel, object: &ReleaseObject, sha256: &str) -> Self {
        Self::upload_to_key(channel.digest_bucket_key(&object.published, sha256), object)
    }

    fn upload_to_key(bucket_key: String, object: &ReleaseObject) -> Self {
        Self {
            program: "wrangler",
            args: vec![
                "r2".to_owned(),
                "object".to_owned(),
                "put".to_owned(),
                bucket_key,
                "--file".to_owned(),
                object.file.display().to_string(),
                "--content-type".to_owned(),
                object.published.content_type.to_owned(),
                "--remote".to_owned(),
            ],
        }
    }

    /// `wrangler r2 object get <bucket>/<key> --pipe --remote`: reads an object
    /// directly from R2 when verifying a `--allow-wire-mismatch` publish before
    /// the new Worker is deployed.
    #[must_use]
    pub fn r2_get(channel: Channel, object: &ReleaseObject) -> Self {
        Self {
            program: "wrangler",
            args: vec![
                "r2".to_owned(),
                "object".to_owned(),
                "get".to_owned(),
                channel.bucket_key(&object.published),
                "--pipe".to_owned(),
                "--remote".to_owned(),
            ],
        }
    }

    /// `docker buildx build --file <stage>/Containerfile --platform … --tag … <stage>`
    ///
    /// The staging directory is the build context: it holds both `flycod`
    /// binaries under their published names, the installer, the entrypoint
    /// and the Containerfile, so the image is built from exactly the bytes
    /// the bucket gets. A real publish builds both architectures and pushes
    /// the manifest list, since a multi-platform build cannot be loaded into
    /// the local daemon; a dry run builds the host's own architecture and
    /// loads it, so it can be started and asked its version.
    #[must_use]
    pub fn image_build(
        channel: Channel,
        stage_dir: &Path,
        wire_protocol_version: u32,
        only_wire_tag: bool,
        push: bool,
    ) -> Self {
        let mut args = vec![
            "buildx".to_owned(),
            "build".to_owned(),
            "--file".to_owned(),
            stage_dir.join(CONTAINERFILE).display().to_string(),
            "--platform".to_owned(),
            if push {
                "linux/amd64,linux/arm64".to_owned()
            } else {
                format!("linux/{}", host_platform())
            },
        ];
        for tag in channel.image_tags(wire_protocol_version, only_wire_tag) {
            args.push("--tag".to_owned());
            args.push(tag);
        }
        args.push(if push { "--push" } else { "--load" }.to_owned());
        args.push(stage_dir.display().to_string());
        Self {
            program: "docker",
            args,
        }
    }

    /// Builds one native architecture of the session image using registry layer
    /// caching.
    ///
    /// A real publish pushes the single-architecture image by digest (no tag
    /// yet) and writes `--metadata-file` so the finalize job can assemble the
    /// multi-architecture manifest list once every architecture succeeds. A dry
    /// run loads the built image locally under `tags[0]`.
    #[must_use]
    pub fn image_build_arch(
        architecture: Architecture,
        stage_dir: &Path,
        dry_run_tag: Option<&str>,
    ) -> Self {
        let cache_ref = architecture.image_cache_ref();
        let mut args = vec![
            "buildx".to_owned(),
            "build".to_owned(),
            "--file".to_owned(),
            stage_dir.join(CONTAINERFILE).display().to_string(),
            "--platform".to_owned(),
            architecture.docker_platform(),
            "--cache-from".to_owned(),
            format!("type=registry,ref={cache_ref}"),
        ];
        if let Some(tag) = dry_run_tag {
            args.push("--tag".to_owned());
            args.push(tag.to_owned());
            args.push("--load".to_owned());
        } else {
            args.push("--cache-to".to_owned());
            args.push(format!("type=registry,ref={cache_ref},mode=max"));
            args.push("--output".to_owned());
            args.push(format!(
                "type=image,name={},push-by-digest=true,name-canonical=true,push=true",
                flyco_core::release::SESSION_IMAGE
            ));
            args.push("--metadata-file".to_owned());
            args.push(
                architecture
                    .image_metadata_file(stage_dir)
                    .display()
                    .to_string(),
            );
        }
        args.push(stage_dir.display().to_string());
        Self {
            program: "docker",
            args,
        }
    }

    /// Builds May from the pinned upstream commit for one native
    /// architecture and drops the xz archive under [`Architecture::may_bin_dir`].
    ///
    /// Same `buildx --target` machinery as the session image: the
    /// `may-artifact` stage of the staged Containerfile is a `FROM scratch`
    /// carrying only `may-linux-<uname>.xz`, so `--output type=local` writes
    /// the archive straight into the staging directory the rest of the
    /// publish reads. `write_cache` is the non-dry-run case: the registry
    /// layer cache keeps a repeat May build off the compile when the
    /// Containerfile did not change.
    #[must_use]
    pub fn may_build(architecture: Architecture, stage_dir: &Path, write_cache: bool) -> Self {
        let cache_ref = architecture.may_cache_ref();
        let mut args = vec![
            "buildx".to_owned(),
            "build".to_owned(),
            "--file".to_owned(),
            stage_dir.join(CONTAINERFILE).display().to_string(),
            "--platform".to_owned(),
            architecture.docker_platform(),
            "--target".to_owned(),
            "may-artifact".to_owned(),
            "--build-arg".to_owned(),
            format!("MAY_COMMIT={MAY_COMMIT}"),
            "--cache-from".to_owned(),
            format!("type=registry,ref={cache_ref}"),
        ];
        if write_cache {
            args.push("--cache-to".to_owned());
            args.push(format!("type=registry,ref={cache_ref},mode=max"));
        }
        args.push("--output".to_owned());
        args.push(format!(
            "type=local,dest={}",
            architecture.may_bin_dir(stage_dir).display()
        ));
        args.push(stage_dir.display().to_string());
        Self {
            program: "docker",
            args,
        }
    }

    /// Merges per-architecture image digests pushed by `image_build_arch` into
    /// one multi-architecture manifest list tagged with every release tag.
    #[must_use]
    pub fn image_merge_manifests(tags: &[String], digests: &[String]) -> Self {
        let mut args = vec![
            "buildx".to_owned(),
            "imagetools".to_owned(),
            "create".to_owned(),
        ];
        for tag in tags {
            args.push("--tag".to_owned());
            args.push(tag.clone());
        }
        for digest in digests {
            args.push(format!("{}@{digest}", flyco_core::release::SESSION_IMAGE));
        }
        Self {
            program: "docker",
            args,
        }
    }

    /// `docker run --rm --entrypoint /usr/local/bin/flycod <tag> --version`
    ///
    /// The one check a dry run can make on the image: that the daemon inside
    /// starts on this architecture and is the build that was just staged.
    #[must_use]
    pub fn image_smoke(tag: &str) -> Self {
        Self {
            program: "docker",
            args: vec![
                "run".to_owned(),
                "--rm".to_owned(),
                "--entrypoint".to_owned(),
                "/usr/local/bin/flycod".to_owned(),
                tag.to_owned(),
                "--version".to_owned(),
            ],
        }
    }

    /// `docker manifest inspect <tag>`: reads the pushed manifest back from
    /// the registry, which is the image's equivalent of reading a checksum
    /// back from the control plane.
    #[must_use]
    pub fn image_inspect(tag: &str) -> Self {
        Self {
            program: "docker",
            args: vec!["manifest".to_owned(), "inspect".to_owned(), tag.to_owned()],
        }
    }

    /// The command to spawn, arguments passed individually.
    #[must_use]
    pub fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(self.program);
        command.args(&self.args);
        command
    }
}

impl fmt::Display for Invocation {
    /// Renders the invocation the way an operator would type it, for logs.
    /// This is never executed — [`Invocation::command`] is.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.program)?;
        for argument in &self.args {
            write!(
                formatter,
                " {}",
                shell_escape::escape(Cow::Borrowed(argument.as_str()))
            )?;
        }
        Ok(())
    }
}

/// The wire-protocol coupling between the daemon being published and the
/// control plane already deployed on the channel.
///
/// A daemon speaking a version the Worker refuses is rejected at attach, so
/// every machine provisioned after such a publish is dead on arrival. The
/// check is made before the build, not after, so a mismatch costs no
/// cross-compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireCheck {
    /// Channel whose deployment was asked.
    pub channel: Channel,
    /// `flyco_core::WIRE_PROTOCOL_VERSION` this build speaks.
    pub publishing: u32,
    /// What the channel's `/v1/healthz` reports.
    pub deployed: u32,
    /// Whether the operator deliberately accepted a mismatch.
    pub allowed_mismatch: bool,
}

/// A publish refused because the two planes would speak different protocols.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{origin} speaks wire protocol {deployed} and this build speaks {publishing}: \
     every machine provisioned from it would be refused at attach. \
     Deploy the control plane first, or pass --allow-wire-mismatch."
)]
pub struct WireMismatch {
    /// Origin that was asked.
    origin: &'static str,
    /// Version it reported.
    deployed: u32,
    /// Version this build speaks.
    publishing: u32,
}

impl WireCheck {
    /// Whether this publish may proceed.
    ///
    /// # Errors
    ///
    /// Returns [`WireMismatch`] when the versions differ and the operator did
    /// not pass `--allow-wire-mismatch`.
    pub const fn approve(self) -> Result<(), WireMismatch> {
        if self.publishing == self.deployed || self.allowed_mismatch {
            return Ok(());
        }
        Err(WireMismatch {
            origin: self.channel.origin,
            deployed: self.deployed,
            publishing: self.publishing,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use askama::Template as _;
    use flyco_core::release::{ASSETS, OBJECT_COUNT, OBJECTS};

    use super::{
        ARCHITECTURES, ArchitectureArtifacts, CHANNELS, Channel, Checksum, Invocation, Release,
        ReleaseObject, WireCheck, asset_source,
    };

    /// The one channel that exists, as `--channel dev` resolves it.
    fn dev() -> Channel {
        "dev".parse().expect("dev is a channel")
    }

    #[test]
    fn a_checksum_line_is_exactly_what_sha256sum_check_reads() {
        let checksum = Checksum::of("flycod-linux-x86_64", b"");

        assert_eq!(
            checksum.render().expect("render"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  flycod-linux-x86_64\n"
        );
    }

    #[test]
    fn a_checksum_line_separates_digest_and_name_with_two_spaces() {
        let line = Checksum::of("flycod-linux-aarch64", b"payload")
            .render()
            .expect("render");
        let (digest, rest) = line.split_at(64);

        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(rest, "  flycod-linux-aarch64\n");
    }

    #[test]
    fn a_release_publishes_the_eleven_objects_in_upload_order() {
        let release = release();

        assert_eq!(
            release
                .objects()
                .map(ReleaseObject::name)
                .collect::<Vec<_>>(),
            [
                "flycod-linux-x86_64",
                "flycod-linux-x86_64.sha256",
                "may-linux-x86_64.xz",
                "may-linux-x86_64.xz.sha256",
                "flycod-linux-aarch64",
                "flycod-linux-aarch64.sha256",
                "may-linux-aarch64.xz",
                "may-linux-aarch64.xz.sha256",
                "flycod.service",
                "flycod-host.service",
                "flycod.sh",
            ]
        );
    }

    /// The publisher and the control plane are one allowlist or they are a
    /// broken release: an object nobody serves is a wasted upload, and a name
    /// the Worker serves that no publish writes is a permanent 404.
    #[test]
    fn a_release_publishes_exactly_the_objects_the_control_plane_serves() {
        let mut published = release()
            .objects()
            .map(|object| object.published)
            .collect::<Vec<_>>();
        let mut allowlisted = OBJECTS.to_vec();
        published.sort_by_key(|object| object.name);
        allowlisted.sort_by_key(|object| object.name);

        assert_eq!(published, allowlisted);
        assert_eq!(published.len(), OBJECT_COUNT);
    }

    #[test]
    fn every_object_is_uploaded_with_the_media_type_it_is_served_as() {
        for object in release().objects() {
            let upload = Invocation::upload(dev(), object);
            let content_type = upload
                .args
                .iter()
                .skip_while(|argument| argument.as_str() != "--content-type")
                .nth(1)
                .expect("the upload declares a content type");

            assert_eq!(content_type, object.published.content_type);
        }
    }

    #[test]
    fn the_installer_and_both_units_are_read_from_the_repository() {
        let root = Path::new("/w");

        assert_eq!(
            ASSETS.map(|asset| asset_source(root, asset)),
            [
                PathBuf::from("/w/xtask/install/flycod.service"),
                PathBuf::from("/w/xtask/install/flycod-host.service"),
                PathBuf::from("/w/xtask/install/flycod.sh"),
            ]
        );
    }

    #[test]
    fn the_binaries_are_attested_rather_than_downloaded_back() {
        let release = release();

        assert_eq!(
            release
                .verified_objects()
                .map(ReleaseObject::name)
                .collect::<Vec<_>>(),
            [
                "flycod-linux-x86_64.sha256",
                "may-linux-x86_64.xz.sha256",
                "flycod-linux-aarch64.sha256",
                "may-linux-aarch64.xz.sha256",
                "flycod.service",
                "flycod-host.service",
                "flycod.sh",
            ]
        );
    }

    #[test]
    fn an_architecture_names_its_target_its_object_and_its_build_output() {
        let [x86_64, aarch64] = ARCHITECTURES;

        assert_eq!(x86_64.zig_target(), "x86_64-unknown-linux-gnu.2.31");
        assert_eq!(aarch64.zig_target(), "aarch64-unknown-linux-gnu.2.31");
        assert_eq!(x86_64.published.binary.name, "flycod-linux-x86_64");
        assert_eq!(
            aarch64.built_binary(Path::new("/w/target")),
            PathBuf::from("/w/target/aarch64-unknown-linux-gnu/release/flycod")
        );
    }

    #[test]
    fn a_publish_tags_the_image_by_channel_wire_version_and_latest_or_wire_only_on_mismatch() {
        let channel = CHANNELS[0];
        assert_eq!(
            channel.image_tags(9, false),
            vec![
                "ghcr.io/may-agent/flyco-session:dev".to_owned(),
                "ghcr.io/may-agent/flyco-session:wire-9".to_owned(),
                "ghcr.io/may-agent/flyco-session:latest".to_owned(),
            ]
        );
        assert_eq!(
            channel.image_tags(9, true),
            vec!["ghcr.io/may-agent/flyco-session:wire-9".to_owned()]
        );
    }

    #[test]
    fn may_build_targets_the_artifact_stage_and_drops_the_archive_in_may_bin() {
        let [x86_64, _] = ARCHITECTURES;
        let stage = Path::new("/tmp/stage");

        let build = Invocation::may_build(x86_64, stage, true);
        assert_eq!(build.program, "docker");
        let args = &build.args;
        assert!(args.contains(&"linux/amd64".to_owned()));
        assert!(args.contains(&"--target".to_owned()));
        assert!(args.contains(&"may-artifact".to_owned()));
        assert!(
            args.iter().any(|a| a.starts_with("MAY_COMMIT=")),
            "the pinned commit is passed as a build arg: {args:?}"
        );
        assert!(
            args.iter()
                .any(|a| a == "type=local,dest=/tmp/stage/may-bin/amd64"),
            "the archive lands under may-bin/<arch>: {args:?}"
        );
        assert!(
            args.iter().any(|a| a.contains("may-buildcache-amd64")),
            "the May stage gets its own registry cache ref: {args:?}"
        );
        // The archive is a local output, never a pushed image.
        assert!(!args.contains(&"--push".to_owned()));
    }

    #[test]
    fn may_build_skips_the_cache_write_on_a_dry_run() {
        let [x86_64, _] = ARCHITECTURES;
        let stage = Path::new("/tmp/stage");

        let build = Invocation::may_build(x86_64, stage, false);
        assert!(!build.args.iter().any(|a| a == "--cache-to"));
        let caching = Invocation::may_build(x86_64, stage, true);
        assert!(caching.args.iter().any(|a| a == "--cache-to"));
    }

    #[test]
    fn a_real_publish_builds_both_architectures_and_pushes_a_dry_run_loads_one() {
        let channel = CHANNELS[0];
        let stage = Path::new("/tmp/stage dir");

        let pushed = Invocation::image_build(channel, stage, 9, false, true);
        assert_eq!(pushed.program, "docker");
        assert!(pushed.args.contains(&"linux/amd64,linux/arm64".to_owned()));
        assert!(pushed.args.contains(&"--push".to_owned()));
        assert!(!pushed.args.contains(&"--load".to_owned()));
        assert_eq!(
            pushed.args.last().map(String::as_str),
            Some("/tmp/stage dir")
        );
        assert!(
            pushed
                .args
                .contains(&"/tmp/stage dir/Containerfile".to_owned()),
            "the Containerfile is read out of the staging directory: {pushed}"
        );
        assert_eq!(
            pushed.args.iter().filter(|arg| *arg == "--tag").count(),
            3,
            "every tag of the publish goes on the one build: {pushed}"
        );

        let mismatch = Invocation::image_build(channel, stage, 9, true, true);
        assert_eq!(
            mismatch.args.iter().filter(|arg| *arg == "--tag").count(),
            1,
            "wire-mismatch only tags :wire-<N>: {mismatch}"
        );
        assert!(
            mismatch
                .args
                .contains(&"ghcr.io/may-agent/flyco-session:wire-9".to_owned())
        );

        let loaded = Invocation::image_build(channel, stage, 9, false, false);
        assert!(
            loaded
                .args
                .contains(&format!("linux/{}", super::host_platform()))
        );
        assert!(loaded.args.contains(&"--load".to_owned()));
        assert!(!loaded.args.contains(&"--push".to_owned()));
    }

    #[test]
    fn upload_invocations_upload_digest_key_before_checksum() {
        let release = release();
        let keys: Vec<String> = release
            .upload_invocations()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        let x86_digest_idx = keys
            .iter()
            .position(|k| {
                k.contains(&release.artifacts[0].flycod.line.digest)
                    && k.ends_with("flycod-linux-x86_64")
            })
            .expect("x86 digest upload present");
        let may_digest_idx = keys
            .iter()
            .position(|k| {
                k.contains(&release.artifacts[0].may.line.digest)
                    && k.ends_with("may-linux-x86_64.xz")
            })
            .expect("x86 May digest upload present");
        let x86_sha_idx = keys
            .iter()
            .position(|k| k.ends_with("flycod-linux-x86_64.sha256"))
            .expect("x86 sha256 upload present");
        let may_sha_idx = keys
            .iter()
            .position(|k| k.ends_with("may-linux-x86_64.xz.sha256"))
            .expect("x86 May sha256 upload present");
        assert!(x86_digest_idx < x86_sha_idx);
        assert!(may_digest_idx < may_sha_idx);
        assert_eq!(
            keys.last().map(String::as_str),
            Some("releases/dev/flycod.sh")
        );
    }

    #[test]
    fn an_architecture_parses_and_names_its_docker_metadata() {
        let x86: super::Architecture = "x86_64".parse().expect("x86_64");
        let arm: super::Architecture = "aarch64".parse().expect("aarch64");
        assert_eq!("amd64".parse::<super::Architecture>(), Ok(x86));
        assert_eq!("arm64".parse::<super::Architecture>(), Ok(arm));
        assert_eq!(x86.docker_platform(), "linux/amd64");
        assert_eq!(arm.docker_platform(), "linux/arm64");
        assert_eq!(
            x86.image_cache_ref(),
            "ghcr.io/may-agent/flyco-session:buildcache-amd64"
        );
        assert_eq!(
            arm.image_cache_ref(),
            "ghcr.io/may-agent/flyco-session:buildcache-arm64"
        );
        let stage = Path::new("/tmp/stage");
        assert_eq!(
            arm.image_bin_path(stage),
            PathBuf::from("/tmp/stage/image-bin/arm64/flycod")
        );
        assert_eq!(
            arm.image_digest_file(stage),
            PathBuf::from("/tmp/stage/image-digest-arm64.txt")
        );
        let err = "riscv64"
            .parse::<super::Architecture>()
            .expect_err("unsupported arch");
        assert_eq!(
            err.to_string(),
            "unknown architecture \"riscv64\"; flyco publishes x86_64, aarch64"
        );
    }

    #[test]
    fn single_arch_image_build_uses_registry_cache_and_push_by_digest() {
        let [x86_64, aarch64] = ARCHITECTURES;
        let stage = Path::new("/tmp/stage");

        let pushed = Invocation::image_build_arch(aarch64, stage, None);
        assert_eq!(pushed.program, "docker");
        assert!(pushed.args.contains(&"linux/arm64".to_owned()));
        assert!(pushed.args.contains(
            &"type=registry,ref=ghcr.io/may-agent/flyco-session:buildcache-arm64".to_owned()
        ));
        assert!(
            pushed.args.contains(
                &"type=registry,ref=ghcr.io/may-agent/flyco-session:buildcache-arm64,mode=max"
                    .to_owned()
            )
        );
        assert!(pushed.args.contains(
            &"type=image,name=ghcr.io/may-agent/flyco-session,push-by-digest=true,name-canonical=true,push=true"
                .to_owned()
        ));
        assert!(
            pushed
                .args
                .contains(&"/tmp/stage/image-metadata-arm64.json".to_owned())
        );

        let dry = Invocation::image_build_arch(
            x86_64,
            stage,
            Some("ghcr.io/may-agent/flyco-session:dev"),
        );
        assert!(dry.args.contains(&"linux/amd64".to_owned()));
        assert!(dry.args.contains(&"--load".to_owned()));
        assert!(!dry.args.contains(&"--cache-to".to_owned()));

        let tags = dev().image_tags(19, false);
        let digests = vec![
            "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_owned(),
            "sha256:2222222222222222222222222222222222222222222222222222222222222222".to_owned(),
        ];
        let merge = Invocation::image_merge_manifests(&tags, &digests);
        assert_eq!(merge.program, "docker");
        assert_eq!(merge.args[..3], ["buildx", "imagetools", "create"]);
        assert_eq!(merge.args.iter().filter(|arg| *arg == "--tag").count(), 3);
        assert!(
            merge
                .args
                .contains(&format!("ghcr.io/may-agent/flyco-session@{}", digests[0]))
        );
        assert!(
            merge
                .args
                .contains(&format!("ghcr.io/may-agent/flyco-session@{}", digests[1]))
        );
    }

    #[test]
    fn the_smoke_test_asks_the_daemon_inside_the_image_its_version() {
        let smoke = Invocation::image_smoke("ghcr.io/may-agent/flyco-session:dev");
        assert_eq!(
            smoke.to_string(),
            "docker run --rm --entrypoint /usr/local/bin/flycod 'ghcr.io/may-agent/flyco-session:dev' --version"
        );
    }

    #[test]
    fn a_channel_addresses_one_bucket_prefix_one_stage_and_one_origin() {
        let channel = dev();

        assert_eq!(
            channel.bucket_key(&flyco_core::release::X86_64.binary),
            format!(
                "flyco-transcripts/releases/dev/wire-{}/flycod-linux-x86_64",
                flyco_core::WIRE_PROTOCOL_VERSION
            )
        );
        assert_eq!(
            channel.stage_dir(Path::new("/w/target")),
            PathBuf::from("/w/target/flycod-release/dev")
        );
        assert_eq!(
            channel.url("flycod-linux-x86_64.sha256"),
            "https://dev.flyco.dev/install/flycod-linux-x86_64.sha256"
        );
        assert_eq!(
            channel.url("flycod.sh"),
            "https://dev.flyco.dev/install/flycod.sh"
        );
        assert_eq!(channel.health_url(), "https://dev.flyco.dev/v1/healthz");
    }

    #[test]
    fn verification_reads_past_the_edge_cache() {
        assert_eq!(
            dev().verification_url("flycod-linux-aarch64.sha256", 17),
            "https://dev.flyco.dev/install/flycod-linux-aarch64.sha256?published=17"
        );
        assert_eq!(
            dev().verification_url("flycod.sh", 17),
            "https://dev.flyco.dev/install/flycod.sh?published=17"
        );
    }

    #[test]
    fn an_unknown_channel_names_the_ones_that_exist() {
        let error = "nightly".parse::<Channel>().expect_err("no such channel");

        assert_eq!(
            error.to_string(),
            "unknown release channel \"nightly\"; flyco publishes dev"
        );
        assert_eq!(CHANNELS.len(), 1);
    }

    #[test]
    fn the_build_command_is_exactly_the_documented_zigbuild() {
        let invocation = Invocation::zigbuild();

        assert_eq!(invocation.program, "cargo");
        assert_eq!(
            invocation.args,
            [
                "zigbuild",
                "--release",
                "-p",
                "flyco-daemon",
                "--bin",
                "flycod",
                "--target",
                "x86_64-unknown-linux-gnu.2.31",
                "--target",
                "aarch64-unknown-linux-gnu.2.31",
            ]
        );
    }

    #[test]
    fn the_upload_command_is_exactly_the_documented_wrangler_put() {
        let invocation = Invocation::upload(
            dev(),
            &ReleaseObject::staged(
                flyco_core::release::X86_64.binary,
                Path::new("/w/target/flycod-release/dev"),
            ),
        );

        assert_eq!(invocation.program, "wrangler");
        assert_eq!(
            invocation.args,
            [
                "r2".to_owned(),
                "object".to_owned(),
                "put".to_owned(),
                format!(
                    "flyco-transcripts/releases/dev/wire-{}/flycod-linux-x86_64",
                    flyco_core::WIRE_PROTOCOL_VERSION
                ),
                "--file".to_owned(),
                "/w/target/flycod-release/dev/flycod-linux-x86_64".to_owned(),
                "--content-type".to_owned(),
                "application/octet-stream".to_owned(),
                "--remote".to_owned(),
            ]
        );
    }

    #[test]
    fn no_invocation_goes_through_a_shell() {
        let release = release();
        let uploads = release
            .objects()
            .map(|object| Invocation::upload(dev(), object))
            .collect::<Vec<_>>();

        for invocation in std::iter::once(Invocation::zigbuild()).chain(uploads) {
            assert!(
                !["sh", "bash", "fish", "zsh", "cmd", "powershell"].contains(&invocation.program),
                "{} is a shell",
                invocation.program
            );
            let command = invocation.command();
            assert_eq!(command.get_program(), invocation.program);
            assert_eq!(
                command
                    .get_args()
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                invocation.args
            );
        }
    }

    #[test]
    fn matching_wire_versions_publish() {
        assert_eq!(
            WireCheck {
                channel: dev(),
                publishing: 4,
                deployed: 4,
                allowed_mismatch: false,
            }
            .approve(),
            Ok(())
        );
    }

    #[test]
    fn a_wire_mismatch_refuses_and_names_both_versions() {
        let error = WireCheck {
            channel: dev(),
            publishing: 4,
            deployed: 3,
            allowed_mismatch: false,
        }
        .approve()
        .expect_err("refused");

        assert!(error.to_string().contains("speaks wire protocol 3"));
        assert!(error.to_string().contains("this build speaks 4"));
        assert!(error.to_string().contains("--allow-wire-mismatch"));
    }

    #[test]
    fn a_wire_mismatch_is_publishable_when_the_operator_accepts_it() {
        assert_eq!(
            WireCheck {
                channel: dev(),
                publishing: 4,
                deployed: 3,
                allowed_mismatch: true,
            }
            .approve(),
            Ok(())
        );
    }

    /// A release staged from placeholder bytes, for the naming assertions.
    fn release() -> Release {
        let stage = Path::new("/w/target/flycod-release/dev");
        let [x86_64, aarch64] = ARCHITECTURES;
        Release {
            channel: dev(),
            artifacts: [
                ArchitectureArtifacts::stage(x86_64, stage, b"x86_64", b"may-x86_64"),
                ArchitectureArtifacts::stage(aarch64, stage, b"aarch64", b"may-aarch64"),
            ],
            assets: ASSETS.map(|asset| ReleaseObject::staged(asset, stage)),
        }
    }
}
