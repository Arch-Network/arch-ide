use std::{fs, path::{Path, PathBuf}, process::Command, sync::OnceLock, env};
use anyhow::anyhow;
use regex::Regex;
use tokio::sync::mpsc;
use tokio::sync::OnceCell;
use cloud_storage::Client;
use tracing::info;
use tokio::process::Command as TokioCommand;
use tokio::io::{BufReader, AsyncBufReadExt};
use std::process::Stdio;
use axum::http::{header, HeaderValue};
use axum::response::IntoResponse;

fn programs_root() -> std::path::PathBuf {
    crate::sandbox::programs_dir()
}
/// Maximum number of source files per build (raised to support larger dropped projects e.g. Whirlpool-style).
const MAX_FILE_AMOUNT: usize = 256;
const MAX_PATH_LENGTH: usize = 128;

/// Arch crate version used by the compilation server: 0.8.4
/// In the production image these crates are a path dependency on the
/// arch-network checkout vendored at image build (`ARCH_SDK_ROOT`, pinned to
/// `arch_network_rev`). Host builds that do not have that checkout still
/// resolve the crates.io releases.

fn use_gcs() -> bool {
    std::env::var("USE_GCS").is_ok()
}

/// True when `s` is a canonical UUID. Build/deploy use the UUID as a path
/// segment, so this guards against traversal (`../`) and other filesystem
/// escapes before we ever join it onto `programs/`.
pub fn is_valid_uuid(s: &str) -> bool {
    uuid::Uuid::try_parse(s).is_ok()
}

/// Wall-clock ceiling for a single compile. A hung or maliciously slow build
/// (deep recursion, runaway proc-macros) is killed once this elapses instead
/// of pinning a worker forever. Override with `BUILD_TIMEOUT_SECS`.
fn build_timeout_secs() -> u64 {
    env::var("BUILD_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(300)
}

static INIT: OnceCell<()> = OnceCell::const_new();
static GCS_CLIENT: OnceLock<Client> = OnceLock::new();

fn get_gcs_bucket() -> String {
    env::var("GCS_BUCKET").unwrap_or_else(|_| "arch-ide-build-artifacts".to_string())
}

fn find_solana_rustc_path() -> Option<String> {
    // Probe common Solana cache locations for the bundled rustc used by cargo-build-sbf
    let cache_root = Path::new("/root/.cache/solana");
    if let Ok(entries) = fs::read_dir(cache_root) {
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path().join("platform-tools/rust/bin/rustc");
            if p.exists() {
                candidates.push(p);
            }
        }
        // Prefer lexicographically last (usually highest vXX directory)
        candidates.sort();
        if let Some(p) = candidates.last() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

/// Cargo.toml template for Satellite framework: arch_program 0.8.4 + arch-satellite-lang 0.32.0.
///
/// The `[features]` block at the bottom is required for IDL extraction. The
/// IdlBuilder spawns a host-target `cargo build --features idl-build` which
/// expands the satellite macros' compile-time IDL emitters; without that
/// feature flag wired here the build is identical to a normal SBF compile.
/// `no-entrypoint` is the canonical Anchor/satellite escape hatch for the
/// host pass — without it, the macro-expanded entrypoint! tries to link
/// against syscalls that don't exist off-chain.
const CARGO_TOML_TEMPLATE_SATELLITE: &str = r#"[package]
name = "__PROGRAM_NAME__"
version = "0.1.0"
edition = "2021"
# platform-tools ships Cargo/rustc 1.84. The MSRV-aware resolver (resolver 3)
# skips releases whose rust-version is newer, e.g. edition2024 crates.
rust-version = "1.84"
resolver = "3"

[lib]
crate-type = ["cdylib"]

[features]
default = []
no-entrypoint = []
no-idl = []
cpi = ["no-entrypoint"]
idl-build = ["arch-satellite-lang/idl-build", "arch-satellite-apl/idl-build"]

[dependencies]
arch_program = "0.8.4"
apl-associated-token-account = { version = "0.8.4", features = ["no-entrypoint"] }
apl-token = { version = "0.8.4", features = ["no-entrypoint"] }
apl-token-metadata = { version = "0.8.4", features = ["no-entrypoint"] }

# Satellite framework. The `init-if-needed` feature unlocks the
# `init_if_needed` account constraint used by examples that are designed
# to be re-runnable from the IDE client.
arch-satellite-lang = { version = "0.32.0", features = ["init-if-needed"] }
arch-satellite-apl = "0.32.0"

# Core serialization/encoding (use "borsh" in code, not "borsh09")
borsh = "^1.5.3"
base64 = { version = "=0.22.1", default-features = false, features = ["alloc"] }
hex = { version = "=0.4.3", default-features = false }
sha256 = { version = "=1.5.0", default-features = false }

# Error handling
thiserror = "^1.0.57"

# Serialization
serde = { version = "^1.0.216", features = ["derive"], default-features = false }

# Memory casting utilities
bytemuck = { version = "^1.20.0", features = ["derive"] }

# Big-integer (U256 via construct_uint!) and array reference (for bn.rs / sparse_swap-style code)
uint = "0.9"
arrayref = "0.3"

# SBF toolchain compatibility: Cargo 1.84 cannot parse crates that use
# edition = "2024" in their Cargo.toml manifest. Many crates in the toml-rs
# ecosystem shipped 1.1.0 / 0.25.6+ releases with edition2024 that Cargo 1.84
# cannot process. These pins cap EVERY affected semver range so the resolver
# never selects an unparseable version. Remove when the SBF toolchain ships
# Cargo >= 1.85.
toml_edit = ">=0.25.0, <0.25.6"
toml_datetime = ">=1.0.0, <1.1.0"
toml_parser = ">=1.0.0, <1.1.0"
toml_writer = ">=1.0.0, <1.1.0"
serde_spanned = ">=1.0.0, <1.1.0"
unicode-segmentation = ">=1.0.0, <1.13.0"
hashbrown = ">=0.14.0, <0.17.0"
indexmap = ">=2.0.0, <2.14.0"

[profile.release]
overflow-checks = true
incremental = true
codegen-units = 256
opt-level = 1
lto = false
debug = false

[profile.release.build-override]
opt-level = 1
incremental = true
codegen-units = 256
"#;

/// Cargo.toml template for native / latest: arch_program 0.8.4.
const CARGO_TOML_TEMPLATE_NATIVE: &str = r#"[package]
name = "__PROGRAM_NAME__"
version = "0.1.0"
edition = "2021"
# platform-tools ships Cargo/rustc 1.84. The MSRV-aware resolver (resolver 3)
# skips releases whose rust-version is newer, e.g. edition2024 crates.
rust-version = "1.84"
resolver = "3"

[lib]
crate-type = ["cdylib"]

[dependencies]
arch_program = "0.8.4"
apl-associated-token-account = { version = "0.8.4", features = ["no-entrypoint"] }
apl-token = { version = "0.8.4", features = ["no-entrypoint"] }
apl-token-metadata = { version = "0.8.4", features = ["no-entrypoint"] }

# Satellite framework
arch-satellite-lang = "0.32.0"
arch-satellite-apl = "0.32.0"

# Core serialization/encoding (use "borsh" in code, not "borsh09")
borsh = "^1.5.3"
base64 = { version = "=0.22.1", default-features = false, features = ["alloc"] }
hex = { version = "=0.4.3", default-features = false }
sha256 = { version = "=1.5.0", default-features = false }

# Error handling
thiserror = "^1.0.57"

# Serialization
serde = { version = "^1.0.216", features = ["derive"], default-features = false }

# Memory casting utilities
bytemuck = { version = "^1.20.0", features = ["derive"] }

# Big-integer (U256 via construct_uint!) and array reference (for bn.rs / sparse_swap-style code)
uint = "0.9"
arrayref = "0.3"

# SBF toolchain compatibility: see satellite template for explanation
toml_edit = ">=0.25.0, <0.25.6"
toml_datetime = ">=1.0.0, <1.1.0"
toml_parser = ">=1.0.0, <1.1.0"
toml_writer = ">=1.0.0, <1.1.0"
serde_spanned = ">=1.0.0, <1.1.0"
unicode-segmentation = ">=1.0.0, <1.13.0"
hashbrown = ">=0.14.0, <0.17.0"
indexmap = ">=2.0.0, <2.14.0"

[profile.release]
overflow-checks = true
incremental = true
codegen-units = 256
opt-level = 1
lto = false
debug = false

[profile.release.build-override]
opt-level = 1
incremental = true
codegen-units = 256
"#;

/// Framework / SDK version selector. Used to pick the right Cargo.toml dependency set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildFramework {
    /// Satellite framework: arch_program 0.8.4 + arch-satellite-lang 0.32.0.
    Satellite,
    /// Native / latest: arch_program 0.8.4.
    Native,
}

fn build_diagnostics_enabled() -> bool {
    // Off by default to preserve caching + keep builds fast.
    // Enable ad-hoc with BUILD_DIAGNOSTICS=1 in the server environment.
    env::var("BUILD_DIAGNOSTICS")
        .map(|v| !v.trim().is_empty() && v.trim() != "0" && v.trim().to_lowercase() != "false")
        .unwrap_or(false)
}

fn render_program_cargo_toml(program_name: &str, framework: BuildFramework) -> String {
    let template = match framework {
        BuildFramework::Satellite => CARGO_TOML_TEMPLATE_SATELLITE,
        BuildFramework::Native => CARGO_TOML_TEMPLATE_NATIVE,
    };
    let rendered = template.replace("__PROGRAM_NAME__", program_name);
    match vendored_sdk_root() {
        Some(root) => rewrite_arch_sdk_paths(&rendered, &root),
        None => rendered,
    }
}

/// Crates.io coordinates replaced with the prefetched arch-network tree.
/// The token that used to fetch this repo never enters the compile sandbox.
fn rewrite_arch_sdk_paths(toml: &str, sdk_root: &Path) -> String {
    let root = sdk_root.to_string_lossy();
    let replacements = [
        (
            "arch_program = \"0.8.4\"",
            format!("arch_program = {{ path = \"{root}/program\" }}"),
        ),
        (
            "apl-token-metadata = { version = \"0.8.4\", features = [\"no-entrypoint\"] }",
            format!(
                "apl-token-metadata = {{ path = \"{root}/token-metadata\", features = [\"no-entrypoint\"] }}"
            ),
        ),
        (
            "apl-associated-token-account = { version = \"0.8.4\", features = [\"no-entrypoint\"] }",
            format!(
                "apl-associated-token-account = {{ path = \"{root}/associated-token-account\", features = [\"no-entrypoint\"] }}"
            ),
        ),
        (
            "apl-token = { version = \"0.8.4\", features = [\"no-entrypoint\"] }",
            format!(
                "apl-token = {{ path = \"{root}/token\", features = [\"no-entrypoint\"] }}"
            ),
        ),
    ];
    let mut out = toml.to_string();
    for (from, to) in replacements {
        out = out.replace(from, &to);
    }
    out
}

fn arch_sdk_root() -> std::path::PathBuf {
    env::var_os("ARCH_SDK_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/opt/arch-sdk"))
}

fn vendored_sdk_root() -> Option<std::path::PathBuf> {
    let root = arch_sdk_root();
    let vendor = env::var_os("CARGO_VENDOR_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/opt/cargo-vendor"));
    let home = env::var_os("ARCH_CARGO_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/opt/cargo-home"));
    if root.join("program/Cargo.toml").is_file()
        && vendor.is_dir()
        && home.join("config.toml").is_file()
    {
        Some(root)
    } else {
        None
    }
}

fn offline_cargo_home() -> Option<String> {
    if vendored_sdk_root().is_none() {
        return None;
    }
    let home = env::var_os("ARCH_CARGO_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/opt/cargo-home"));
    home.to_str().map(|s| s.to_string())
}

/// Environment variables that must not be visible to rustc. User code can
/// read them at compile time via `option_env!` and `include_str!("/proc/self/environ")`.
const SCRUBBED_ENV: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_PAT",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
];

/// Remove credentials from this process and point cargo at the vendored SDK
/// when the image baked one in. Child compiles inherit the result.
pub fn prepare_compile_environment() {
    for key in SCRUBBED_ENV {
        env::remove_var(key);
    }
    env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    env::set_var("CARGO_NET_GIT_FETCH_WITH_CLI", "false");
    if let Some(lib) = crate::link_local::preload_path() {
        env::set_var("LD_PRELOAD", lib);
    }
    if let Some(home) = offline_cargo_home() {
        env::set_var("CARGO_HOME", &home);
        env::set_var("CARGO_NET_OFFLINE", "true");
        let revision_path = arch_sdk_root().join("REVISION");
        match fs::read_to_string(&revision_path) {
            Ok(rev) => {
                let rev = rev.trim();
                info!("Compiling against vendored arch-network SDK {rev}");
                if let Ok(expected) = env::var("ARCH_NETWORK_REV") {
                    if !expected.is_empty() && expected != rev {
                        tracing::warn!(
                            "ARCH_NETWORK_REV={expected} does not match the SDK baked into this image ({rev}). The server will not fetch; rebuild the image to change the pin."
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Vendored SDK has no REVISION file ({}): {e}", revision_path.display());
            }
        }
    }
}

/// `cargo` and `git` invocations that compile user code.
///
/// Offline mode and `CARGO_NET_GIT_FETCH_WITH_CLI=false` are cargo's
/// `--offline` switch: the flag is an environment/config setting so it also
/// covers `cargo-build-sbf`'s child cargo and the IDL host build, which do
/// not receive an extra CLI argument.
macro_rules! apply_build_sandbox {
    ($cmd:expr) => {{
        let cmd = &mut $cmd;
        for key in SCRUBBED_ENV {
            cmd.env_remove(*key);
        }
        cmd.env("AWS_EC2_METADATA_DISABLED", "true");
        cmd.env("CARGO_NET_GIT_FETCH_WITH_CLI", "false");
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        if let Some(home) = offline_cargo_home() {
            cmd.env("CARGO_HOME", home);
            cmd.env("CARGO_NET_OFFLINE", "true");
        }
        if let Some(lib) = crate::link_local::preload_path() {
            cmd.env("LD_PRELOAD", lib);
        }
    }};
}

pub async fn init() -> anyhow::Result<()> {
    INIT.get_or_try_init(|| async {
        let programs_dir = programs_root();
        if !programs_dir.exists() {
            fs::create_dir_all(&programs_dir)?;
        }

        // Cargo walks parent directories for a manifest. A Cargo.toml in the
        // programs root would be visible to every build, and an unreadable one
        // makes `cargo metadata` fail. Each project carries its own manifest.
        let parent_manifest = programs_dir.join("Cargo.toml");
        if parent_manifest.exists() {
            fs::remove_file(&parent_manifest)?;
        }

        Ok::<(), anyhow::Error>(())
    }).await?;

    Ok(())
}

/// Warms up the build cache by pre-compiling dependencies
/// This significantly speeds up the first user build
pub async fn warmup() -> anyhow::Result<()> {
    info!("🔥 Warming up build cache by pre-compiling dependencies...");

    let warmup_id = "warmup-cache";
    let warmup_dir = programs_root().join(warmup_id);

    // Check if warmup build already exists (cached from previous run)
    if crate::sandbox::build_cache_ready() {
        info!("Build cache already warm");
        return Ok(());
    }
    let binary_path = warmup_dir.join("target/deploy/warmup.so");
    if binary_path.exists() {
        let _ = crate::sandbox::publish_build_cache(&warmup_dir.join("target"));
        let _ = crate::sandbox::lock_private_dir(&warmup_dir);
        info!("Build cache already warm (found existing warmup build)");
        return Ok(());
    }

    // Create warmup project directory structure
    fs::create_dir_all(&warmup_dir)?;
    let src_dir = warmup_dir.join("src");
    fs::create_dir_all(&src_dir)?;

    // Create minimal Cargo.toml with all dependencies
    let cargo_toml = render_program_cargo_toml("warmup", BuildFramework::Satellite);
    fs::write(warmup_dir.join("Cargo.toml"), cargo_toml)?;

    // Create minimal lib.rs that uses the dependencies
    let lib_rs = r#"use arch_program::{
    account::AccountInfo,
    entrypoint,
    program_error::ProgramError,
    pubkey::Pubkey,
};
use borsh::{BorshDeserialize, BorshSerialize};

entrypoint!(process_instruction);

pub fn process_instruction(
    _program_id: &Pubkey,
    _accounts: &[AccountInfo],
    _instruction_data: &[u8],
) -> Result<(), ProgramError> {
    Ok(())
}
"#;
    fs::write(src_dir.join("lib.rs"), lib_rs)?;

    if let Err(reason) = crate::sandbox::isolation_ready() {
        info!("Skipping warmup because build isolation is unavailable: {reason}");
        return Ok(());
    }

    // Run the build in the background (don't block server startup)
    let warmup_dir_clone = warmup_dir.clone();
    tokio::spawn(async move {
        info!("🔨 Starting background warmup build...");
        let start = std::time::Instant::now();
        let sandbox = match crate::sandbox::prepare_project("warmup-cache") {
            Ok(sandbox) => sandbox,
            Err(e) => {
                info!("⚠️  Warmup isolation setup failed: {}", e);
                return;
            }
        };

        let mut warmup_cmd = TokioCommand::new("cargo-build-sbf");
        warmup_cmd.args([
            "build-sbf",
            "--offline",
            "--skip-tools-install",
            "--manifest-path",
            &warmup_dir_clone.join("Cargo.toml").to_string_lossy(),
        ]);
        crate::sandbox::configure_command(&mut warmup_cmd, &sandbox, build_timeout_secs());
        let mut child = match warmup_cmd
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                info!("⚠️  Warmup build failed: {}", e);
                let _ = crate::sandbox::lock_private_dir(&warmup_dir_clone);
                crate::sandbox::release_project("warmup-cache");
                return;
            }
        };
        let child_pid = child.id().unwrap_or(0);
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut err = String::new();
            if let Some(stderr) = stderr {
                let mut reader = BufReader::new(stderr);
                let _ = tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut err).await;
            }
            err
        });
        let timeout = std::time::Duration::from_secs(build_timeout_secs());
        let result = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                if child_pid != 0 {
                    crate::sandbox::kill_process_group(child_pid);
                }
                let _ = child.start_kill();
                crate::sandbox::reap_uid(sandbox.uid);
                info!("⚠️  Warmup build timed out");
                let _ = crate::sandbox::lock_private_dir(&warmup_dir_clone);
                crate::sandbox::release_project("warmup-cache");
                return;
            }
        };
        let warmup_stderr = stderr_task.await.unwrap_or_default();
        if child_pid != 0 {
            crate::sandbox::kill_process_group(child_pid);
        }
        crate::sandbox::reap_uid(sandbox.uid);

        match result {
            Ok(status) if status.success() => {
                let elapsed = start.elapsed();
                if let Err(e) = crate::sandbox::publish_build_cache(&warmup_dir_clone.join("target")) {
                    info!("Warmup finished but the read-only cache was not published: {e}");
                }
                // Native manifests do not enable the same satellite features as
                // the satellite warmup. Build that set too so a new native
                // project can reuse the cached proc-macro artifacts.
                if let Err(e) = warm_native_cache().await {
                    info!("Native warmup cache was not published: {e}");
                }
                let elapsed = start.elapsed();
                info!("Build cache warmed up successfully in {:.1}s", elapsed.as_secs_f64());
            }
            Ok(status) => {
                info!("⚠️  Warmup build exited with status: {}", status);
                if !warmup_stderr.is_empty() {
                    info!(
                        "Warmup stderr: {}",
                        crate::redact::redact_secrets(&warmup_stderr)
                    );
                }
            }
            Err(e) => {
                info!("⚠️  Warmup build failed: {}", e);
            }
        }
        if let Err(e) = crate::sandbox::lock_private_dir(&warmup_dir_clone) {
            info!("Warmup directory was not locked: {e}");
        }
        crate::sandbox::release_project("warmup-cache");
    });

    info!("✅ Warmup build started in background (server ready to accept requests)");
    Ok(())
}

async fn warm_native_cache() -> anyhow::Result<()> {
    let warmup_dir = programs_root().join("warmup-native");
    fs::create_dir_all(warmup_dir.join("src"))?;
    let cargo_toml = render_program_cargo_toml("warmup_native", BuildFramework::Native);
    fs::write(warmup_dir.join("Cargo.toml"), cargo_toml)?;
    fs::write(
        warmup_dir.join("src/lib.rs"),
        "use arch_program::{account::AccountInfo, entrypoint, program_error::ProgramError, pubkey::Pubkey};\nentrypoint!(process_instruction);\npub fn process_instruction(_program_id: &Pubkey, _accounts: &[AccountInfo], _instruction_data: &[u8]) -> Result<(), ProgramError> { Ok(()) }\n",
    )?;
    let sandbox = crate::sandbox::prepare_project("warmup-native")?;
    let mut cmd = TokioCommand::new("cargo-build-sbf");
    cmd.args([
        "build-sbf",
        "--offline",
        "--skip-tools-install",
        "--manifest-path",
        &warmup_dir.join("Cargo.toml").to_string_lossy(),
    ]);
    crate::sandbox::configure_command(&mut cmd, &sandbox, build_timeout_secs());
    let mut child = cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let child_pid = child.id().unwrap_or(0);
    let timeout = std::time::Duration::from_secs(build_timeout_secs());
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            if child_pid != 0 {
                crate::sandbox::kill_process_group(child_pid);
            }
            crate::sandbox::reap_uid(sandbox.uid);
            let _ = crate::sandbox::lock_private_dir(&warmup_dir);
            crate::sandbox::release_project("warmup-native");
            return Err(anyhow!("native warmup timed out"));
        }
    };
    if child_pid != 0 {
        crate::sandbox::kill_process_group(child_pid);
    }
    crate::sandbox::reap_uid(sandbox.uid);
    let merged = if status.success() {
        crate::sandbox::merge_build_cache(&warmup_dir.join("target"))
    } else {
        Err(anyhow!("native warmup exited with {status}"))
    };
    let _ = crate::sandbox::lock_private_dir(&warmup_dir);
    crate::sandbox::release_project("warmup-native");
    merged
}

pub type Files = Vec<[String; 2]>;

/// Output of a `program::build` call. We carry both the raw build log
/// (stderr from `cargo-build-sbf`) and an optional IDL JSON string for
/// satellite framework projects whose macro tree exposes the
/// `arch-satellite-lang` IDL surface.
///
/// `idl_json` is intentionally optional: extraction is best-effort and a
/// failure there must never fail the SBF build itself, since the binary
/// is the deploy artifact and the IDL is metadata.
pub struct BuildOutcome {
    pub stderr: String,
    pub program_name: String,
    pub idl_json: Option<String>,
    /// Authoritative success signal: the deployable `.so` exists after the
    /// compile. Any stale binary is deleted before the build starts, so this
    /// can't be satisfied by a previous run's artifact.
    pub success: bool,
}

/// Placeholder program id in Satellite/counter template; substituted at build time when program_id_hex is provided.
/// Satellite/Solana BPF declare_id! expects 64 hex chars (error: "program id must be 64 hex chars").
const DECLARE_ID_PLACEHOLDER: &str = "declare_id!(\"1111111111111111111111111111111111111111111111111111111111111111\")";

pub async fn build(
    uuid: &str,
    program_name: &str,
    files: &Files,
    framework: BuildFramework,
    program_id_hex: Option<&str>,
    output_tx: Option<mpsc::Sender<String>>, // if present, each line is sent for live UI updates
) -> anyhow::Result<BuildOutcome> {
    println!("Starting build for program: {} (framework: {:?})", program_name, framework);

    // Defense-in-depth: the caller validates the UUID, but this value becomes a
    // filesystem path below, so reject non-UUID input here too.
    if !is_valid_uuid(uuid) {
        return Err(anyhow!("Invalid UUID"));
    }

    // Check file count
    if files.len() > MAX_FILE_AMOUNT {
        return Err(anyhow!("Exceeded maximum file amount({MAX_FILE_AMOUNT})"));
    }

    // Check file paths
    static ALLOWED_REGEX: OnceLock<Regex> = OnceLock::new();
    let allowed_regex = ALLOWED_REGEX.get_or_init(|| Regex::new(r"^/src/[\w/-]+\.rs$").unwrap());
    let is_valid = files.iter().all(|[path, _]| {
        allowed_regex.is_match(path)
            && path.len() <= MAX_PATH_LENGTH
            && !path.contains("..")
            && !path.contains("//")
    });
    if !is_valid {
        return Err(anyhow!("Invalid path"));
    }

    if let Err(reason) = crate::sandbox::isolation_ready() {
        return Err(anyhow!("Build isolation is unavailable: {reason}"));
    }

    // Get or create program directory using UUID
    let program_path = programs_root().join(uuid);
    println!("Program directory: {:?}", program_path);
    let build_sandbox = crate::sandbox::prepare_project(uuid)?;

    // Ensure the program directory and its subdirectories exist
    fs::create_dir_all(&program_path)?;
    fs::create_dir_all(program_path.join("src"))?;
    fs::create_dir_all(program_path.join("target/deploy"))?;

    // Write source files (substitute declare_id! in lib.rs when program_id_base58 is set)
    println!("Writing source files...");
    for [path, content] in files {
        let relative_path = path.trim_start_matches('/');
        let file_path = program_path.join(relative_path);
        println!("Writing file: {:?}", file_path);

        let parent = file_path.parent().expect("Should have parent");
        fs::create_dir_all(parent)?;
        let content_to_write: String = if relative_path == "src/lib.rs" {
            match program_id_hex {
                Some(hex) if content.contains(DECLARE_ID_PLACEHOLDER) => {
                    let hex_trim = hex.trim_start_matches("0x");
                    if hex_trim.len() != 64 || !hex_trim.chars().all(|c| c.is_ascii_hexdigit()) {
                        println!("Warning: program_id_hex should be 64 hex chars, got {} chars; substituting anyway", hex_trim.len());
                    }
                    let replacement = format!("declare_id!(\"{}\")", hex_trim);
                    println!("Substituting declare_id! placeholder with program id (hex) in lib.rs");
                    content.replace(DECLARE_ID_PLACEHOLDER, &replacement)
                }
                _ => content.clone(),
            }
        } else {
            content.clone()
        };
        fs::write(&file_path, &content_to_write)?;
    }

    // Create program-specific Cargo.toml with sanitized name
    println!("Creating Cargo.toml...");
    let safe_program_name = program_name.replace(|c: char| !c.is_alphanumeric(), "_");

    // Remove any stale binary from a previous build under this UUID so that
    // post-build "does the .so exist" is a trustworthy success signal.
    let binary_path = program_path
        .join("target/deploy")
        .join(format!("{}.so", safe_program_name));
    if binary_path.exists() {
        println!("Removing stale binary from previous build: {:?}", binary_path);
        fs::remove_file(&binary_path)?;
    }
    let cargo_toml = render_program_cargo_toml(&safe_program_name, framework);
    let manifest_path = program_path.join("Cargo.toml");

    // Debug output for Cargo.toml creation
    println!("Writing Cargo.toml to: {:?}", manifest_path);
    println!("Cargo.toml contents:\n{}", cargo_toml);

    // Write Cargo.toml and verify it exists
    fs::write(&manifest_path, &cargo_toml)?;
    if !manifest_path.exists() {
        return Err(anyhow!("Failed to create Cargo.toml file"));
    }

    // Each project keeps its own target directory and cargo home. Shared
    // caches stay read-only to the build user.
    let target_dir = program_path.join("target");
    fs::create_dir_all(target_dir.join("deploy"))?;
    let shared_target = target_dir.clone();
    let _ = build_sandbox.uid;

    // Always remove any existing Cargo.lock so Cargo re-resolves with the
    // version caps in [dependencies] (proc-macro-crate, toml_edit, toml_datetime).
    let lock_file = program_path.join("Cargo.lock");
    if lock_file.exists() {
        println!("Removing existing Cargo.lock to allow fresh dependency resolution with SBF-compatible pins.");
        fs::remove_file(&lock_file)?;
    }

    // Check if cargo is installed
    println!("Checking if cargo is installed...");
    let cargo_path = Command::new("which").arg("cargo").output();

    if let Ok(output) = cargo_path {
        if output.status.success() {
            println!("Cargo is installed at: {}", String::from_utf8_lossy(&output.stdout));
        } else {
            println!("Cargo is not installed. Attempting to use PATH environment variable.");
            // Try to find cargo in PATH
            if let Ok(path) = env::var("PATH") {
                println!("PATH: {}", path);
            }

            return Err(anyhow!("cargo is not installed"));
        }
    } else {
        println!("Failed to check if cargo is installed: {}", cargo_path.err().unwrap());
    }

    // Check Cargo version to determine if we need the lockfile bump flag
    println!("Checking Cargo version...");
    let cargo_version_output = Command::new("cargo")
        .arg("--version")
        .output();

    let needs_lockfile_bump = match cargo_version_output {
        Ok(output) => {
            if output.status.success() {
                let cargo_version = String::from_utf8_lossy(&output.stdout);
                println!("Detected Cargo version: {}", cargo_version);
                cargo_version.contains("1.75")
            } else {
                println!("Failed to get Cargo version: {}", String::from_utf8_lossy(&output.stderr));
                false
            }
        },
        Err(e) => {
            println!("Error checking Cargo version: {}", e);
            false
        }
    };

    // Create string bindings with absolute paths
    let manifest_path_str = program_path
        .canonicalize()
        .unwrap_or(program_path.clone())
        .join("Cargo.toml")
        .to_str()
        .expect("Manifest path should be UTF-8")
        .to_string();

    let deploy_dir_str = program_path
        .canonicalize()
        .unwrap_or(program_path.clone())
        .join("target/deploy")
        .to_str()
        .expect("Deploy directory path should be UTF-8")
        .to_string();

    let shared_target_str = shared_target
        .canonicalize()
        .unwrap_or(shared_target.clone())
        .to_str()
        .expect("Target directory path should be UTF-8")
        .to_string();

    // Files were written as root. Hand the tree to the build user before compile.
    crate::sandbox::prepare_project(uuid)?;

    // Verify paths exist
    println!("Verifying paths exist:");
    println!("Manifest path exists: {}", Path::new(&manifest_path_str).exists());
    println!("Deploy dir exists: {}", Path::new(&deploy_dir_str).exists());
    println!("Target exists: {}", Path::new(&shared_target_str).exists());

    let mut getrandom_diag = String::new();
    if false && build_diagnostics_enabled() {
        // Pre-build diagnostic: find who depends on getrandom
        println!("Running diagnostics: 'cargo tree -i getrandom'...");
        let mut tree_cmd = Command::new("cargo");
        tree_cmd
            .args(["tree", "-i", "getrandom"]) // show inverse deps of getrandom
            .current_dir(&program_path);
        apply_build_sandbox!(tree_cmd);
        let tree_diag_output = tree_cmd.output();

        match tree_diag_output {
            Ok(output) => {
                let out = crate::redact::redact_secrets(&String::from_utf8_lossy(&output.stdout));
                let err = crate::redact::redact_secrets(&String::from_utf8_lossy(&output.stderr));
                println!("cargo tree (stdout):\n{}", out);
                if !err.is_empty() { println!("cargo tree (stderr):\n{}", err); }
                getrandom_diag.push_str("\n--- cargo tree -i getrandom ---\n");
                getrandom_diag.push_str(&out);
                if !err.is_empty() {
                    getrandom_diag.push_str("\n[stderr from cargo tree]\n");
                    getrandom_diag.push_str(&err);
                }
            },
            Err(e) => {
                let msg = format!("Failed to run cargo tree: {}", e);
                println!("{}", msg);
                getrandom_diag.push_str("\n--- cargo tree -i getrandom failed ---\n");
                getrandom_diag.push_str(&msg);
            }
        }
    }

    if false && build_diagnostics_enabled() {
        // NOTE: This is intentionally diagnostics-only. Running cargo update each build destroys
        // incremental caching and forces re-resolving/downloading crates.
        println!("Running diagnostics: cargo update -p bytemuck ...");
        let mut update_cmd = Command::new("cargo");
        update_cmd
            .args(["update", "-p", "bytemuck"])
            .current_dir(&program_path);
        apply_build_sandbox!(update_cmd);
        let update_status = update_cmd.output();

        match update_status {
            Ok(output) => {
                println!(
                    "Cargo update output: {}",
                    crate::redact::redact_secrets(&String::from_utf8_lossy(&output.stdout))
                );
                if !output.status.success() {
                    println!(
                        "Cargo update stderr: {}",
                        crate::redact::redact_secrets(&String::from_utf8_lossy(&output.stderr))
                    );
                    println!("Warning: cargo update failed, but continuing with build anyway");
                }
            },
            Err(e) => println!("Failed to run cargo update: {}", e),
        }
    }

    // Check the Solana rust version
    println!("Checking Solana rust version...");
    let rustc_path = find_solana_rustc_path().unwrap_or_else(|| "rustc".to_string());
    let solana_rust_version = Command::new(&rustc_path)
        .arg("--version")
        .output();

    match solana_rust_version {
        Ok(output) => {
            if output.status.success() {
                println!("Solana rust version: {}", String::from_utf8_lossy(&output.stdout));
            } else {
                println!(
                    "Failed to get Solana rust version using '{}': {}",
                    rustc_path,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        },
        Err(e) => println!("Error checking Solana rust version: {}", e),
    }

    // Print absolute paths for debugging
    println!("Using absolute paths:");
    println!("Manifest path: {}", manifest_path_str);
    println!("Deploy dir: {}", deploy_dir_str);
    println!("Shared target: {}", shared_target_str);

    // Build the args vector with absolute paths
    let mut build_args = vec![
        "build-sbf",
        "--offline",
        "--skip-tools-install",
        "--manifest-path",
        &manifest_path_str,
        "--sbf-out-dir",
        &deploy_dir_str,
    ];

    if needs_lockfile_bump {
        println!("Adding lockfile bump flag to build args.");
        build_args.extend(["--", "-Znext-lockfile-bump"]);
    }

    println!("Executing build command with args: {:?}", build_args);
    println!("Current working directory: {:?}", std::env::current_dir()?);

    // Make sure the cargo-build-sbf command is in PATH
    let cargo_build_sbf_path = Command::new("which")
        .arg("cargo-build-sbf")
        .output();

    if let Ok(output) = cargo_build_sbf_path {
        if !output.status.success() {
            println!("cargo-build-sbf not found in PATH. This may cause build failures.");
        } else {
            println!("cargo-build-sbf found at: {}", String::from_utf8_lossy(&output.stdout));
        }
    }

    let mut child_cmd = TokioCommand::new("cargo-build-sbf");
    child_cmd
        .args(&build_args)
        .env("CARGO_BUILD_INCREMENTAL", "true")
        .env("CARGO_PROFILE_RELEASE_INCREMENTAL", "true")
        .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "256")
        .env("RUST_LOG", "debug")
        .env("RUST_BACKTRACE", "1")
        .env("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_DEBUG", "false")
        .env("CARGO_DEP_BYTEMUCK_DERIVE_VERSION", "1.5.0")
        .current_dir(&program_path); // Keep this to maintain relative path resolution
    crate::sandbox::configure_command(&mut child_cmd, &build_sandbox, build_timeout_secs());
    let mut child = child_cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to start isolated build: {e}"))?;
    let child_pid = child.id().unwrap_or(0);

    // CRITICAL: Read stdout and stderr in PARALLEL to avoid deadlock
    // If we read sequentially, the child process can hang if one buffer fills up
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_tx = output_tx.clone();
    let stderr_tx = output_tx.clone();

    let stdout_handle = tokio::spawn(async move {
        let mut lines = String::new();
        if let Some(stdout) = stdout {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let line = crate::redact::redact_secrets(&line);
                println!("stdout: {}", line);
                if let Some(ref tx) = stdout_tx {
                    let _ = tx.send(line.clone()).await;
                }
                lines.push_str(&line);
                lines.push('\n');
            }
        }
        lines
    });

    let stderr_handle = tokio::spawn(async move {
        let mut lines = String::new();
        if let Some(stderr) = stderr {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let line = crate::redact::redact_secrets(&line);
                println!("stderr: {}", line);
                if let Some(ref tx) = stderr_tx {
                    let _ = tx.send(line.clone()).await;
                }
                lines.push_str(&line);
                lines.push('\n');
            }
        }
        lines
    });

    // Wait for the streams to drain and the process to exit, bounded by a
    // hard timeout. Reads happen before `wait()` because the child can block
    // on a full pipe buffer; a hung compile keeps both pending, so the timeout
    // wraps the whole thing and we kill the child if it fires.
    let timeout = std::time::Duration::from_secs(build_timeout_secs());
    let wait_future = async {
        let (stdout_result, stderr_result) = tokio::join!(stdout_handle, stderr_handle);
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((stdout_result, stderr_result, status))
    };

    let (stdout_result, stderr_result, status) =
        match tokio::time::timeout(timeout, wait_future).await {
            Ok(res) => res?,
            Err(_) => {
                // Dropping `wait_future` released the mutable borrow on `child`.
                if child_pid != 0 {
                    crate::sandbox::kill_process_group(child_pid);
                }
                let _ = child.start_kill();
                crate::sandbox::reap_uid(build_sandbox.uid);
                return Err(anyhow!(
                    "Build timed out after {}s and was terminated",
                    timeout.as_secs()
                ));
            }
        };
    if child_pid != 0 {
        crate::sandbox::kill_process_group(child_pid);
    }
    crate::sandbox::reap_uid(build_sandbox.uid);

    let stdout_lines = stdout_result.unwrap_or_default();
    let mut stderr_lines = stderr_result.unwrap_or_default();

    // Success requires the deployable binary to exist (stale ones were removed
    // pre-build). The exit status is the primary signal; the "Finished release"
    // marker keeps the historical tolerance for toolchain versions that exit
    // nonzero despite producing a valid binary.
    let binary_created = binary_path.exists();
    let finished_marker = stdout_lines.contains("Finished release")
        || stderr_lines.contains("Finished release");
    let build_succeeded = binary_created && (status.success() || finished_marker);
    println!(
        "Build result: exit={:?}, binary_created={}, finished_marker={}, succeeded={}",
        status.code(),
        binary_created,
        finished_marker,
        build_succeeded
    );

    if !build_succeeded {
        // Include pre-build diagnostics to help identify the source of getrandom
        if !getrandom_diag.is_empty() {
            stderr_lines.push_str(&crate::redact::redact_secrets(&getrandom_diag));
            stderr_lines.push('\n');
        }
        // Return the stderr output even on failure
        return Ok(BuildOutcome {
            stderr: stderr_lines,
            program_name: safe_program_name,
            idl_json: None,
            success: false,
        });
    }

    println!("Build command executed successfully.");

    // After successful build, upload to GCS
    if use_gcs() {
        let binary_data = fs::read(&binary_path)?;
        let uuid = uuid.to_string();
        let safe_program_name = safe_program_name.clone();
        tokio::spawn(async move {
            if let Err(e) = upload_to_gcs(&uuid, &safe_program_name, &binary_data).await {
                eprintln!("Failed to upload binary to GCS: {}", e);
            }
        });
    }

    // Best-effort IDL extraction (Satellite framework only). We run this
    // AFTER the SBF build succeeds + the binary is present, so the deploy
    // path is never blocked by IDL issues. Any failure here is logged and
    // swallowed — the manual importer remains the fallback.
    let idl_json = if matches!(framework, BuildFramework::Satellite) {
        let canonical = program_path
            .canonicalize()
            .unwrap_or_else(|_| program_path.clone());
        match extract_idl(&canonical, output_tx.clone()).await {
            Ok(Some(json)) => {
                println!("[IDL] Extraction succeeded ({} bytes)", json.len());
                if let Some(ref tx) = output_tx {
                    let _ = tx.send(format!("[IDL] Extracted IDL ({} bytes)", json.len())).await;
                }
                Some(json)
            }
            Ok(None) => {
                println!("[IDL] No IDL produced (program may lack #[program] macros)");
                None
            }
            Err(e) => {
                let message = crate::redact::redact_secrets(&format!(
                    "[IDL] Extraction failed (non-fatal): {e}"
                ));
                println!("{message}");
                if let Some(ref tx) = output_tx {
                    let _ = tx.send(message).await;
                }
                None
            }
        }
    } else {
        None
    };

    Ok(BuildOutcome {
        stderr: stderr_lines,
        program_name: safe_program_name,
        idl_json,
        success: true,
    })
}

/// Best-effort IDL extraction for a satellite-framework program.
///
/// Strategy: hand the program's path to `arch-satellite-lang-idl`'s public
/// `IdlBuilder`, which:
///   1. Spawns `cargo build --features idl-build,no-entrypoint` against a
///      host target (NOT SBF) under a separate `target/` directory.
///   2. Captures the macro-expanded compile-time IDL emitters' output.
///   3. Returns a typed `Idl` struct that we serialize as JSON.
///
/// We run it inside `spawn_blocking` because the builder is synchronous
/// and would otherwise pin the tokio worker thread for the duration of
/// the (potentially minute-long) host compile.
async fn extract_idl(
    program_path: &Path,
    output_tx: Option<mpsc::Sender<String>>,
) -> anyhow::Result<Option<String>> {
    let path = program_path.to_path_buf();

    if let Some(ref tx) = output_tx {
        let _ = tx.send(format!("[IDL] Extracting IDL from {}", path.display())).await;
    }

    let uuid = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("IDL path is missing a project id"))?
        .to_string();
    let sandbox = crate::sandbox::prepare_project(&uuid)?;
    let helper = idl_helper_path();
    let path_arg = path.to_string_lossy().to_string();

    let mut cmd = TokioCommand::new(&helper);
    cmd.arg(&path_arg).current_dir(&path);
    crate::sandbox::configure_command(&mut cmd, &sandbox, build_timeout_secs());
    // IdlBuilder selects this toolchain and otherwise falls back to nightly.
    // The image installs nightly up front so the helper does not download it.
    cmd.env("RUSTUP_TOOLCHAIN", "nightly");
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to start isolated IDL helper: {e}"))?;
    let child_pid = child.id().unwrap_or(0);
    let timeout = std::time::Duration::from_secs(build_timeout_secs());
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(result) => result.map_err(|e| anyhow!("IDL helper failed: {e}"))?,
        Err(_) => {
            if child_pid != 0 {
                crate::sandbox::kill_process_group(child_pid);
            }
            crate::sandbox::reap_uid(sandbox.uid);
            return Err(anyhow!("IDL helper timed out"));
        }
    };
    if child_pid != 0 {
        crate::sandbox::kill_process_group(child_pid);
    }
    crate::sandbox::reap_uid(sandbox.uid);

    if !output.status.success() {
        let err = crate::redact::redact_secrets(&String::from_utf8_lossy(&output.stderr));
        println!("[IDL] IdlBuilder rejected the program: {err}");
        return Ok(None);
    }
    let json = String::from_utf8(output.stdout)
        .map_err(|e| anyhow!("IDL helper returned non-utf8 output: {e}"))?;
    let json = json.trim().to_string();
    if json.is_empty() {
        return Ok(None);
    }
    Ok(Some(json))
}

fn idl_helper_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("arch-idl");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("/usr/local/bin/arch-idl")
}

async fn upload_to_gcs(uuid: &str, program_name: &str, binary_data: &[u8]) -> anyhow::Result<()> {
    if !use_gcs() {
        return Ok(());
    }

    info!("Starting GCS upload for program {} with UUID {}", program_name, uuid);
    let client = GCS_CLIENT.get_or_init(|| {
        info!("Initializing GCS client");
        Client::default()
    });

    let bucket = get_gcs_bucket();
    let object_name = format!("binaries/{}/{}.so", uuid, program_name);
    info!("Uploading to GCS bucket {} with path {}", bucket, object_name);

    client.object().create(
        &bucket,
        binary_data.to_vec(),
        &object_name,
        "application/octet-stream",
    ).await?;

    info!("Successfully uploaded program binary to GCS");
    Ok(())
}

async fn download_from_gcs(uuid: &str, program_name: &str) -> anyhow::Result<Vec<u8>> {
    let client = Client::default();

    let bucket = get_gcs_bucket();

    let object_name = format!("binaries/{}/{}.so", uuid, program_name);
    println!("Attempting to download from GCS: bucket={}, object={}", bucket, object_name);

    match client.object().download(&bucket, &object_name).await {
        Ok(data) => {
            println!("Successfully downloaded binary from GCS, size: {} bytes", data.len());
            Ok(data)
        },
        Err(e) => {
            println!("Failed to download from GCS: {}", e);
            Err(anyhow::anyhow!("Failed to download from GCS: {}", e))
        }
    }
}

pub async fn get_binary(uuid: &str, program_name: &str) -> std::io::Result<Vec<u8>> {
    let safe_program_name = program_name.replace(|c: char| !c.is_alphanumeric(), "_");
    let binary_filename = format!("{}.so", safe_program_name);

    // First try to get from the exact UUID path
    let program_path = programs_root()
        .join(uuid)
        .join("target/deploy")
        .join(&binary_filename);

    if program_path.exists() {
        println!("Reading binary from exact UUID path: {:?}", program_path);
        return fs::read(program_path).map_err(|e| {
            println!("Failed to read local binary: {}", e);
            e
        });
    }

    // Only ever serve the binary for the requested UUID. We deliberately do
    // NOT scan other build directories for a matching program name — doing so
    // would leak one user's compiled binary to anyone who guesses the name.
    // If it isn't under this UUID locally, fall back to GCS (also UUID-scoped).
    println!("Binary not found locally for UUID, attempting to fetch from GCS");
    download_from_gcs(uuid, &safe_program_name)
        .await
        .map_err(|e| {
            println!("Failed to download binary from GCS: {}", e);
            std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
        })
}

/// Remove build directories older than `ttl_secs`, reclaiming disk from
/// abandoned builds. Only UUID-named directories are eligible, so the shared
/// caches (`target`, `.cargo`, `warmup-cache`) and the root `Cargo.toml` are
/// never touched. Runs on a background interval from `main`.
pub async fn cleanup_old_builds(ttl_secs: u64) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let programs_dir = programs_root();
        let entries = match fs::read_dir(programs_dir) {
            Ok(e) => e,
            Err(_) => return Ok(()), // nothing to clean yet
        };

        let now = std::time::SystemTime::now();
        let ttl = std::time::Duration::from_secs(ttl_secs);
        let mut removed = 0usize;

        for entry in entries.flatten() {
            let path = entry.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };

            // Only ever delete per-build directories (UUID-named). This
            // protects the shared cache dirs from being swept.
            if !path.is_dir() || !is_valid_uuid(name) {
                continue;
            }

            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok());

            if let Some(age) = age {
                if age > ttl {
                    match fs::remove_dir_all(&path) {
                        Ok(()) => {
                            crate::sandbox::release_project(name);
                            removed += 1;
                        }
                        Err(e) => println!("[CLEANUP] Failed to remove {:?}: {}", path, e),
                    }
                }
            }
        }

        if removed > 0 {
            println!("[CLEANUP] Removed {} stale build director{}", removed, if removed == 1 { "y" } else { "ies" });
        }
        Ok(())
    })
    .await
    .map_err(|e| anyhow!("cleanup join error: {}", e))?
}

#[cfg(test)]
mod tests {
    use super::is_valid_uuid;

    #[test]
    fn accepts_canonical_uuids() {
        assert!(is_valid_uuid("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_uuid(&uuid::Uuid::new_v4().to_string()));
    }

    #[test]
    fn rejects_path_traversal_and_junk() {
        assert!(!is_valid_uuid("../../etc/passwd"));
        assert!(!is_valid_uuid("..%2F..%2Fetc"));
        assert!(!is_valid_uuid("550e8400-e29b-41d4-a716-446655440000/../other"));
        assert!(!is_valid_uuid(""));
        assert!(!is_valid_uuid("warmup-cache"));
        assert!(!is_valid_uuid("target"));
    }

    #[test]
    fn vendored_sdk_manifest_uses_paths_and_no_credentials() {
        let rendered = super::render_program_cargo_toml("demo", super::BuildFramework::Satellite);
        let rewritten = super::rewrite_arch_sdk_paths(&rendered, std::path::Path::new("/opt/arch-sdk"));
        assert!(rewritten.contains("arch_program = { path = \"/opt/arch-sdk/program\" }"));
        assert!(rewritten.contains(
            "apl-token = { path = \"/opt/arch-sdk/token\", features = [\"no-entrypoint\"] }"
        ));
        assert!(rewritten.contains(
            "apl-token-metadata = { path = \"/opt/arch-sdk/token-metadata\", features = [\"no-entrypoint\"] }"
        ));
        assert!(rewritten.contains(
            "apl-associated-token-account = { path = \"/opt/arch-sdk/associated-token-account\", features = [\"no-entrypoint\"] }"
        ));
        assert!(!rewritten.contains("arch_program = \"0.8.4\""));
        assert!(!rewritten.contains("x-oauth-basic"));
        assert!(!rewritten.contains("github.com"));
        assert!(!rewritten.contains("ghp_"));
        let native = super::rewrite_arch_sdk_paths(
            &super::render_program_cargo_toml("demo", super::BuildFramework::Native),
            std::path::Path::new("/opt/arch-sdk"),
        );
        assert!(native.contains("arch_program = { path = \"/opt/arch-sdk/program\" }"));
        assert!(!native.contains("https://"));
    }
}

// Instead, create a wrapper type for binary data
#[derive(Debug)]
pub struct BinaryData(pub Vec<u8>);

impl IntoResponse for BinaryData {
    fn into_response(self) -> axum::response::Response<axum::body::Body> {
        let content_length = self.0.len().to_string();

        let mut response = axum::response::Response::new(axum::body::Body::from(self.0));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        response.headers_mut().insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&content_length).unwrap(),
        );
        response.headers_mut().insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        response
    }
}