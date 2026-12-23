//! The Data API export: builds an app's entities, or reuses the build of the same schema hash,
//! and writes the package a user runs on their own cluster (the images as OCI layouts, the app
//! chart, values.yaml, push-images.sh, a README, the entities source and build-entities.sh) as one zip.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::executor::{push_entities, registry_host, schema_hash, short_name, write_and_build, WASM_LAYER};

/// PACKAGE_LAYOUT numbers what a package contains; a stored package of another layout is rebuilt, not
/// served. 1: all five images, chart, generated code. 2: plus the entities source and
/// build-entities.sh. 3: entities only; the shared components come with the platform release it names.
const PACKAGE_LAYOUT: u32 = 3;

/// LAYOUT_FILE records PACKAGE_LAYOUT inside the zip.
const LAYOUT_FILE: &str = ".kompilre-package";

/// compile_and_export writes the app's Data API package, reusing an earlier package or build; returns the zip's path.
pub fn compile_and_export(
    files: &[(String, String)],
    repo_root: &str,
    registry_url: &str,
    app_id: &str,
) -> Result<String, String> {
    if app_id.trim().is_empty() {
        return Err("compile_and_export called without an app_id".to_string());
    }
    let hash = schema_hash(files)?;
    let root = Path::new(repo_root);
    let out_dir = export_dir(root);
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    let zip_path = out_dir.join(package_name(app_id, &hash));
    tracing::info!(plugin = "kompilre-compiler", app_id = %app_id, schema_hash = %hash, "compile-and-export start");

    if zip_path.exists() {
        match package_layout(&zip_path) {
            Some(PACKAGE_LAYOUT) => {
                tracing::info!(plugin = "kompilre-compiler", package = %zip_path.display(), "package already exported for this schema, reused");
                return stored(&zip_path, false);
            }
            found => {
                tracing::info!(plugin = "kompilre-compiler", package = %zip_path.display(), layout = ?found, current = PACKAGE_LAYOUT, "package written by an older Kompilre, rebuilt");
                std::fs::remove_file(&zip_path).map_err(|e| format!("remove {}: {e}", zip_path.display()))?;
            }
        }
    }

    let registry = registry_host(registry_url).to_string();
    let entities_ref = format!("{registry}/graphily/entities:{hash}");
    if oras(&["manifest", "fetch", "--plain-http", "--descriptor", &entities_ref], None).is_ok() {
        tracing::info!(plugin = "kompilre-compiler", image = %entities_ref, "entities already built for this schema, reused");
    } else {
        let wasm = write_and_build(files, root)?;
        push_entities(&wasm, registry_url, &hash)?;
    }

    let staging = out_dir.join(format!(".staging-{app_id}-{hash}"));
    let written = write_package(&staging, files, root, &registry, app_id, &hash)
        .and_then(|()| zip_dir(&staging, &zip_path));
    let _ = std::fs::remove_dir_all(&staging);
    written?;
    tracing::info!(plugin = "kompilre-compiler", package = %zip_path.display(), "Data API package written");
    stored(&zip_path, true)
}

/// package_layout reads the PACKAGE_LAYOUT a stored zip was written with; None for a zip from before
/// the layout was recorded.
fn package_layout(zip_path: &Path) -> Option<u32> {
    let out = Command::new("unzip").arg("-p").arg(zip_path).arg(LAYOUT_FILE).output().ok()?;
    out.status.success().then(|| parse_layout(&String::from_utf8_lossy(&out.stdout)))?
}

/// parse_layout reads `layout=<n>` from a LAYOUT_FILE.
fn parse_layout(text: &str) -> Option<u32> {
    text.lines().find_map(|line| line.strip_prefix("layout=")).and_then(|v| v.trim().parse().ok())
}

/// stored copies the package to the export bucket when one is configured; returns its URL, else its
/// path. A freshly written package replaces the bucket's copy; a reused one is uploaded only if missing.
fn stored(zip_path: &Path, fresh: bool) -> Result<String, String> {
    match UploadTarget::from_env() {
        Some(target) => target.upload(zip_path, fresh),
        None => Ok(zip_path.display().to_string()),
    }
}

/// UploadTarget is the S3 bucket finished packages are copied to (KOMPILRE_EXPORT_S3_*), under data-api/.
struct UploadTarget {
    url: String,
    bucket: String,
    access_key: String,
    secret_key: String,
    region: String,
}

impl UploadTarget {
    /// from_env reads KOMPILRE_EXPORT_S3_URL, _BUCKET, _ACCESS_KEY, _SECRET_KEY and _REGION; None unless all are set.
    fn from_env() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Some(UploadTarget {
            url: var("KOMPILRE_EXPORT_S3_URL")?.trim_end_matches('/').to_string(),
            bucket: var("KOMPILRE_EXPORT_S3_BUCKET")?,
            access_key: var("KOMPILRE_EXPORT_S3_ACCESS_KEY")?,
            secret_key: var("KOMPILRE_EXPORT_S3_SECRET_KEY")?,
            region: var("KOMPILRE_EXPORT_S3_REGION").unwrap_or_else(|| "us-east-1".to_string()),
        })
    }

    /// object_url is where a package of this file name lives in the bucket.
    fn object_url(&self, file_name: &str) -> String {
        format!("{}/{}/data-api/{file_name}", self.url, self.bucket)
    }

    /// upload puts the zip in the bucket (creating the bucket on first use); with `replace` false it
    /// keeps a copy that is there already.
    fn upload(&self, zip_path: &Path, replace: bool) -> Result<String, String> {
        let file_name = zip_path.file_name().and_then(|n| n.to_str()).unwrap_or("package.zip");
        let url = self.object_url(file_name);
        if !replace && self.curl(&["--head", &url]).is_ok() {
            tracing::info!(plugin = "kompilre-compiler", url = %url, "package already in the export bucket");
            return Ok(url);
        }
        // A bucket that exists already answers 409; only the upload below has to succeed.
        let _ = self.curl(&["--request", "PUT", &format!("{}/{}", self.url, self.bucket)]);
        let file = zip_path.display().to_string();
        self.curl(&["--upload-file", &file, "--header", "Content-Type: application/zip", &url])
            .map_err(|e| format!("uploading the package to {url} failed: {e}"))?;
        tracing::info!(plugin = "kompilre-compiler", url = %url, "package uploaded to the export bucket");
        Ok(url)
    }

    /// curl runs a SigV4-signed curl; the credentials go in on stdin, never on the command line.
    fn curl(&self, args: &[&str]) -> Result<(), String> {
        use std::io::Write;
        let mut child = Command::new("curl")
            .args(["--silent", "--show-error", "--fail", "--config", "-"])
            .args(["--aws-sigv4", &format!("aws:amz:{}:s3", self.region)])
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("curl failed to start: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            writeln!(stdin, "user = \"{}:{}\"", self.access_key, self.secret_key)
                .map_err(|e| format!("curl stdin: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}

/// package_name is the package's file name; keep in step with json-compiler's package_name.
pub fn package_name(app_id: &str, hash: &str) -> String {
    format!("{app_id}-data-api-{hash}.zip")
}

/// export_dir is where packages are kept: KOMPILRE_EXPORT_DIR, else <repo>/build/exports.
fn export_dir(root: &Path) -> PathBuf {
    std::env::var("KOMPILRE_EXPORT_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("build/exports"))
}

/// Platform is the Betty Blocks platform release a package runs on. Its version is also the tag of
/// the shared Graphily components (gateway, data-engine, security, actions), which come with it.
struct Platform {
    version: String,
    wasmcloud: Option<String>,
}

impl Platform {
    /// read takes the release from the platform chart in the repo (k8s/platform/Chart.yaml);
    /// KOMPILRE_PLATFORM_VERSION overrides its version.
    fn read(root: &Path) -> Result<Platform, String> {
        let chart_path = root.join("k8s/platform/Chart.yaml");
        let from_chart = std::fs::read_to_string(&chart_path).ok().and_then(|chart| platform_release(&chart));
        let env_version = std::env::var("KOMPILRE_PLATFORM_VERSION").ok().filter(|v| !v.trim().is_empty());
        match (env_version, from_chart) {
            (Some(version), chart) => Ok(Platform { version, wasmcloud: chart.and_then(|p| p.wasmcloud) }),
            (None, Some(chart)) => Ok(chart),
            (None, None) => Err(format!(
                "no platform release to build the package for: {} has no version and KOMPILRE_PLATFORM_VERSION is unset",
                chart_path.display()
            )),
        }
    }

    /// name is how a README names the release: "<version> (wasmCloud <release>)".
    fn name(&self) -> String {
        match &self.wasmcloud {
            Some(release) => format!("{} (wasmCloud {release})", self.version),
            None => self.version.clone(),
        }
    }
}

/// platform_release reads the platform chart's top-level `version` and `appVersion` (the wasmCloud release).
fn platform_release(chart_yaml: &str) -> Option<Platform> {
    let field = |key: &str| {
        chart_yaml
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(|v| v.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
    };
    Some(Platform { version: field("version:")?, wasmcloud: field("appVersion:") })
}

/// package_images lists the package's images as (name, tag): only the app's entities, built for its
/// schema; the shared components come with the platform release.
fn package_images(hash: &str) -> Vec<(String, String)> {
    vec![("entities".to_string(), hash.to_string())]
}

/// write_package fills `staging` with the package's files.
fn write_package(
    staging: &Path,
    files: &[(String, String)],
    root: &Path,
    registry: &str,
    app_id: &str,
    hash: &str,
) -> Result<(), String> {
    if staging.exists() {
        std::fs::remove_dir_all(staging).map_err(|e| format!("clear {}: {e}", staging.display()))?;
    }
    let images_dir = staging.join("images");
    std::fs::create_dir_all(&images_dir).map_err(|e| format!("create {}: {e}", images_dir.display()))?;

    let platform = Platform::read(root)?;
    let images = package_images(hash);
    for (name, tag) in &images {
        let source = format!("{registry}/graphily/{name}:{tag}");
        let layout = format!("{name}:{tag}");
        oras(&["cp", "--from-plain-http", &source, "--to-oci-layout", &layout], Some(&images_dir))
            .map_err(|e| format!("copying {source} into the package failed: {e}"))?;
    }

    copy_dir(&root.join("k8s/chart"), &staging.join("chart"))?;
    write_file(&staging.join("values.yaml"), &values_yaml(app_id, hash, &platform.version))?;
    write_source(&staging.join("source"), files, root)?;
    let script = staging.join("push-images.sh");
    write_file(&script, &push_images_sh(&images))?;
    set_executable(&script)?;
    let build_script = staging.join("build-entities.sh");
    write_file(&build_script, &build_entities_sh())?;
    set_executable(&build_script)?;
    write_file(&staging.join("README.md"), &readme(app_id, hash, &platform))?;
    write_file(&staging.join(LAYOUT_FILE), &format!("layout={PACKAGE_LAYOUT}\n"))
}

/// ENTITIES_CRATE are the parts of crates/entities every app shares; the app's own code goes in generated/.
const ENTITIES_CRATE: [&str; 3] = ["Cargo.toml", "src", "wit"];

/// write_source writes a Cargo workspace that rebuilds this app's entities component on its own:
/// Graphily's workspace manifest cut down to entities, with its lockfile, toolchain, build flags
/// and patches, then the entities crate with the app's generated code and its schema.json.
fn write_source(dir: &Path, files: &[(String, String)], root: &Path) -> Result<(), String> {
    write_file(&dir.join("Cargo.toml"), &entities_workspace(&read_file(&root.join("Cargo.toml"))?)?)?;
    write_file(
        &dir.join(".cargo/config.toml"),
        &without_target_dir(&read_file(&root.join(".cargo/config.toml"))?),
    )?;
    copy_path(&root.join("rust-toolchain.toml"), &dir.join("rust-toolchain.toml"))?;
    // Cargo.lock is gitignored, so a host that never built has none; cargo then resolves afresh.
    let lock = root.join("Cargo.lock");
    if lock.exists() {
        copy_path(&lock, &dir.join("Cargo.lock"))?;
    } else {
        tracing::warn!(plugin = "kompilre-compiler", "no Cargo.lock to ship: the package's source resolves its dependencies afresh");
    }
    copy_dir(&root.join("patches"), &dir.join("patches"))?;

    let crate_dir = dir.join("crates/entities");
    for part in ENTITIES_CRATE {
        copy_path(&root.join("crates/entities").join(part), &crate_dir.join(part))?;
    }
    for (name, content) in files {
        if name == "schema.json" {
            let pretty = serde_json::from_str::<serde_json::Value>(content)
                .and_then(|v| serde_json::to_string_pretty(&v))
                .unwrap_or_else(|_| content.clone());
            write_file(&dir.join("schema.json"), &pretty)?;
        } else {
            write_file(&crate_dir.join("generated").join(name), content)?;
        }
    }
    write_file(&dir.join(".gitignore"), "/target\n")
}

/// entities_workspace cuts Graphily's workspace manifest down to the entities crate, keeping the
/// shared package fields, dependency versions, patches and build profiles the image was built with.
fn entities_workspace(manifest: &str) -> Result<String, String> {
    let start = manifest
        .find("members = [")
        .ok_or("the workspace Cargo.toml has no `members = [` list")?;
    let end = manifest[start..]
        .find("\n]")
        .map(|i| start + i + 2)
        .ok_or("the workspace Cargo.toml's members list does not end in a `]` line")?;
    Ok(format!(
        "# Graphily's workspace manifest, cut down by Kompilre's export to the entities crate.\n{}members = [\"crates/entities\"]{}",
        &manifest[..start],
        &manifest[end..]
    ))
}

/// without_target_dir drops Graphily's shared target-dir from .cargo/config.toml, so builds land in source/target.
fn without_target_dir(config: &str) -> String {
    config
        .lines()
        .filter(|line| !line.trim_start().starts_with("target-dir"))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// BUILD_ENTITIES_SH rebuilds entities from source/ and pushes it where the chart pulls it from.
const BUILD_ENTITIES_SH: &str = r#"#!/bin/sh
# build-entities.sh builds the entities component from source/ and pushes it to your registry.
# Usage: ./build-entities.sh <registry> <tag> [oras flags, e.g. --plain-http for a registry without TLS]
# Then set app.schemaHash to <tag> in values.yaml and run helm upgrade.
# Needs rustup (it installs the toolchain source/rust-toolchain.toml names) and oras.
set -eu
USAGE="usage: ./build-entities.sh <registry> <tag> [--plain-http]"
REGISTRY="${1:?$USAGE}"
TAG="${2:?$USAGE}"
shift 2
cd "$(dirname "$0")/source"
cargo build --release --target wasm32-wasip2 --features wasm-component -p entities
cd "${CARGO_TARGET_DIR:-target}/wasm32-wasip2/release"
oras push "$REGISTRY/graphily/entities:$TAG" "entities.wasm:@WASM_LAYER@" "$@"
echo "Pushed $REGISTRY/graphily/entities:$TAG. Set app.schemaHash: $TAG in values.yaml, then helm upgrade."
"#;

/// build_entities_sh renders build-entities.sh with the layer media type wasmCloud hosts accept.
fn build_entities_sh() -> String {
    BUILD_ENTITIES_SH.replace("@WASM_LAYER@", WASM_LAYER)
}

/// VALUES_YAML is the package's values.yaml: the app's own values filled in, the user's left empty.
const VALUES_YAML: &str = r#"# Data API values for app @APP_ID@, written by Kompilre's export.
# Fill in the empty ones, then:
#   helm install app-@NAME@ ./chart -f values.yaml --namespace graphily --create-namespace
# Every other setting, with its default, is in chart/values.yaml.

# registry is where ./push-images.sh copied the images; the cluster pulls from it.
registry: ""
# platformVersion is the Betty Blocks platform release this app runs on. The shared components
# (gateway, data-engine, security, actions) come with it: the platform's push-images.sh pushes them
# into the same registry under this tag.
platformVersion: "@VERSION@"

app:
  name: "@NAME@"
  id: "@APP_ID@"
  # host is the hostname this Data API answers on (the frontend proxies to it); unique per app.
  host: ""
  # schemaHash is the entities image's tag; after ./build-entities.sh, set it to the tag you pushed.
  schemaHash: "@HASH@"
  # dbUrl is the app's MySQL 8 database, mysql://user:password@host:3306/database
  # (or leave it empty and set app.db's parts, see chart/values.yaml).
  dbUrl: ""
"#;

/// values_yaml renders VALUES_YAML for one app.
fn values_yaml(app_id: &str, hash: &str, version: &str) -> String {
    VALUES_YAML
        .replace("@APP_ID@", app_id)
        .replace("@NAME@", &short_name(app_id))
        .replace("@HASH@", hash)
        .replace("@VERSION@", version)
}

/// PUSH_IMAGES_HEAD is push-images.sh up to the per-image copies.
const PUSH_IMAGES_HEAD: &str = r#"#!/bin/sh
# push-images.sh copies this package's images into your registry, where the chart expects them.
# Usage: ./push-images.sh <registry> [oras flags, e.g. --to-plain-http for a registry without TLS]
set -eu
REGISTRY="${1:?usage: ./push-images.sh <registry> [--to-plain-http]}"
shift
cd "$(dirname "$0")/images"
"#;

/// push_images_sh renders push-images.sh with one `oras cp` per image.
fn push_images_sh(images: &[(String, String)]) -> String {
    let mut script = PUSH_IMAGES_HEAD.to_string();
    for (name, tag) in images {
        script.push_str(&format!(
            "oras cp --from-oci-layout \"{name}:{tag}\" \"$REGISTRY/graphily/{name}:{tag}\" \"$@\"\n"
        ));
    }
    script.push_str("echo \"Pushed the Data API images to $REGISTRY/graphily. Set registry: $REGISTRY in values.yaml.\"\n");
    script
}

/// README_MD is the package's README.
const README_MD: &str = r#"# Data API for app @APP_ID@

This package runs the app's Data API (Graphily) on your own Kubernetes cluster. It was built
for schema `@HASH@`: when the app's data model changes, download a new package.

## What is in it

| Path | What |
|---|---|
| `images/` | the app's `entities` WebAssembly component as an OCI image layout, built for this app; the Data API's four other components come with the platform |
| `chart/` | the Helm chart that deploys the Data API workload with its ConfigMap and Secret |
| `values.yaml` | this app's chart values; fill in the empty ones |
| `push-images.sh` | copies `images/` into your registry |
| `source/` | the source code of the `entities` component: a Cargo workspace that builds the image in `images/`, with the `schema.json` its code was generated from |
| `build-entities.sh` | builds `entities` from `source/` and pushes it into your registry |

## Before you start

- A Kubernetes cluster with the Betty Blocks platform @PLATFORM@ installed once: its own
  download (`betty-platform-@VERSION@.zip`), which runs NATS, the wasmCloud runtime-operator and
  the Graphily host. Push its images into the registry this package uses: they include the shared
  Graphily components this chart runs (gateway, data-engine, security, actions), tagged `@VERSION@`.
- A container registry the cluster pulls from, and `oras`, `helm` and `kubectl` on your machine.
- A MySQL 8-compatible database the cluster can reach, holding the app's data.

## Install

1. Push the images: `./push-images.sh <your registry>` (add `--to-plain-http` for a registry without TLS).
2. Fill in `values.yaml`: `registry`, `app.host` and `app.dbUrl`. `registry` is the address the
   cluster pulls from, which can differ from the one you pushed to (on a local kind cluster, for
   example, the registry container's address rather than `localhost`).
3. Install into the chart's namespace (`graphily`, the `namespace` value):
   `helm install app-@NAME@ ./chart -f values.yaml --namespace graphily --create-namespace`
4. Wait until it is ready: `kubectl -n graphily get workloaddeployment app-@NAME@` shows `READY`
   `True`. The first start pulls the images and takes about a minute.
5. Query it through the Graphily host, the platform's `graphily-host` Service (namespace
   `wasmcloud`, port 8081), with `app.host` as the `Host` header. From your machine, forward the
   port first; replace `<Model>` with one of the app's models:

   ```sh
   kubectl -n wasmcloud port-forward svc/graphily-host 8081:8081 &
   curl -X POST "http://localhost:8081/graphql/@APP_ID@" -H "Host: <app.host>" \
     -H 'Content-Type: application/json' -d '{"query":"{ all<Model> { totalCount } }"}'
   ```

   A model that is not public answers `Unauthorized`: log in through the app's authentication
   profile first and send the token as `Authorization: Bearer <token>`.

## Change the entities component

`source/` holds the full source code of the `entities` component. `source/crates/entities/generated/`
is the code generated from the app's data model; `source/crates/entities/src/` is the part every
app shares. To run your own changes:

1. Edit the code under `source/crates/entities/`.
2. Build and push it under a tag of your choice:
   `./build-entities.sh <your registry> <tag>` (add `--plain-http` for a registry without TLS).
   It needs `rustup`, which installs the Rust version `source/rust-toolchain.toml` names, and `oras`.
3. Set `app.schemaHash` in `values.yaml` to that tag and upgrade:
   `helm upgrade app-@NAME@ ./chart -f values.yaml --namespace graphily`
4. Wait for `READY` `True` again (step 4 of Install) before you query: the old version keeps
   answering until the new one has started.

A package downloaded again after the data model changes is generated afresh and does not contain
your changes: keep them in version control and apply them to the new `generated/` code.
"#;

/// readme renders README_MD for one app and the platform release it runs on.
fn readme(app_id: &str, hash: &str, platform: &Platform) -> String {
    README_MD
        .replace("@APP_ID@", app_id)
        .replace("@NAME@", &short_name(app_id))
        .replace("@HASH@", hash)
        .replace("@PLATFORM@", &platform.name())
        .replace("@VERSION@", &platform.version)
}

/// oras runs the oras CLI, in `dir` when given, and returns its stderr on failure.
fn oras(args: &[&str], dir: Option<&Path>) -> Result<(), String> {
    let mut cmd = Command::new("oras");
    cmd.args(args);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let out = cmd.output().map_err(|e| format!("oras failed to start: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// zip_dir zips the contents of `dir` into `zip_path`, under a temporary name until it is complete.
fn zip_dir(dir: &Path, zip_path: &Path) -> Result<(), String> {
    let file_name = zip_path.file_name().and_then(|n| n.to_str()).unwrap_or("package.zip");
    let partial = zip_path.with_file_name(format!(".{file_name}.partial.zip"));
    let _ = std::fs::remove_file(&partial);
    let out = Command::new("zip")
        .args(["-q", "-r", "-X"])
        .arg(&partial)
        .arg(".")
        .current_dir(dir)
        .output()
        .map_err(|e| format!("zip failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("zip failed:\n{}", String::from_utf8_lossy(&out.stderr)));
    }
    std::fs::rename(&partial, zip_path).map_err(|e| format!("rename to {}: {e}", zip_path.display()))
}

/// read_file reads `path` as text.
fn read_file(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
}

/// copy_path copies a file or a folder from `src` to `dst`, creating `dst`'s folders.
fn copy_path(src: &Path, dst: &Path) -> Result<(), String> {
    if src.is_dir() {
        return copy_dir(src, dst);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::copy(src, dst).map(|_| ()).map_err(|e| format!("copy {}: {e}", src.display()))
}

/// copy_dir copies `src` into `dst`, recursively.
fn copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let entries = std::fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", src.display()))?;
        let (path, target) = (entry.path(), dst.join(entry.file_name()));
        if path.is_dir() {
            copy_dir(&path, &target)?;
        } else {
            std::fs::copy(&path, &target).map_err(|e| format!("copy {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// write_file writes `content` to `path`, creating its folders.
fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, content).map_err(|e| format!("write {}: {e}", path.display()))
}

/// set_executable marks `path` executable (rwxr-xr-x).
fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "4aeeff65-984b-463a-a00c-3ecd2f68f882";

    /// platform is the release the tests' packages run on.
    fn platform() -> Platform {
        Platform { version: "0.2.0".into(), wasmcloud: Some("2.11.0".into()) }
    }

    /// the_package_ships_only_entities: the shared components come with the platform release.
    #[test]
    fn the_package_ships_only_entities() {
        assert_eq!(package_images("abc123def456"), [("entities".to_string(), "abc123def456".to_string())]);
    }

    /// values_fill_the_apps_own_values_and_leave_the_users_empty never ships a registry, host or DB.
    #[test]
    fn values_fill_the_apps_own_values_and_leave_the_users_empty() {
        let values: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&values_yaml(APP, "abc123def456", "0.2.0")).expect("valid YAML");
        assert_eq!(values["app"]["id"].as_str(), Some(APP));
        assert_eq!(values["app"]["name"].as_str(), Some("4aeeff65984b463aa00c"));
        assert_eq!(values["app"]["schemaHash"].as_str(), Some("abc123def456"));
        assert_eq!(values["platformVersion"].as_str(), Some("0.2.0"), "the platform release, never latest");
        for empty in [&values["registry"], &values["app"]["host"], &values["app"]["dbUrl"]] {
            assert_eq!(empty.as_str(), Some(""));
        }
    }

    /// push_images_copies_entities_where_the_chart_pulls_it_from matches the chart's image path.
    #[test]
    fn push_images_copies_entities_where_the_chart_pulls_it_from() {
        let script = push_images_sh(&package_images("abc123def456"));
        assert!(script.starts_with("#!/bin/sh\n"));
        assert_eq!(script.matches("oras cp --from-oci-layout").count(), 1);
        assert!(script.contains(r#""entities:abc123def456" "$REGISTRY/graphily/entities:abc123def456""#));
    }

    /// the_readme_names_the_app_and_its_schema leaves no placeholder behind.
    #[test]
    fn the_readme_names_the_app_and_its_schema() {
        let text = readme(APP, "abc123def456", &platform());
        assert!(text.contains(APP) && text.contains("abc123def456"));
        assert!(text.contains(
            "helm install app-4aeeff65984b463aa00c ./chart -f values.yaml --namespace graphily --create-namespace"
        ));
        assert!(!text.contains('@'), "no placeholder left");
    }

    /// the_readme_says_which_platform_where_the_host_is_and_to_wait_for_ready covers what a first user missed.
    #[test]
    fn the_readme_says_which_platform_where_the_host_is_and_to_wait_for_ready() {
        let text = readme(APP, "abc123def456", &platform());
        assert!(text.contains("Betty Blocks platform 0.2.0 (wasmCloud 2.11.0) installed once"));
        assert!(text.contains("betty-platform-0.2.0.zip") && text.contains("tagged `0.2.0`"));
        assert!(text.contains("kubectl -n wasmcloud port-forward svc/graphily-host 8081:8081"));
        assert!(text.contains("kubectl -n graphily get workloaddeployment app-4aeeff65984b463aa00c"));
        assert!(!text.contains("<graphily host>"));
    }

    /// the_platform_release_is_read_from_the_platform_charts_top_level_fields, not its dependencies'.
    #[test]
    fn the_platform_release_is_read_from_the_platform_charts_top_level_fields() {
        let chart = "apiVersion: v2\nname: betty-platform\nversion: 0.2.0\nappVersion: \"2.11.0\"\n\ndependencies:\n  - name: nats\n    version: 2.15.1\n";
        let release = platform_release(chart).expect("a release");
        assert_eq!((release.version.as_str(), release.name().as_str()), ("0.2.0", "0.2.0 (wasmCloud 2.11.0)"));
        assert_eq!(platform_release("version: 0.3.0\n").map(|p| p.name()).as_deref(), Some("0.3.0"));
        assert!(platform_release("name: x\n").is_none());
    }

    /// a_package_records_its_layout so one from an older Kompilre is rebuilt instead of served.
    #[test]
    fn a_package_records_its_layout() {
        assert_eq!(parse_layout("layout=3\n"), Some(3));
        assert_eq!(parse_layout(&format!("layout={PACKAGE_LAYOUT}\n")), Some(PACKAGE_LAYOUT));
        assert_eq!(parse_layout(""), None);
        assert_eq!(parse_layout("layout=x\n"), None);
    }

    /// packages_go_under_data_api_in_the_export_bucket gives the URL the Meta API looks for.
    #[test]
    fn packages_go_under_data_api_in_the_export_bucket() {
        let target = UploadTarget {
            url: "http://assets.betty.docker".into(),
            bucket: "data-api-exports".into(),
            access_key: "k".into(),
            secret_key: "s".into(),
            region: "us-east-1".into(),
        };
        assert_eq!(
            target.object_url("a-data-api-abc.zip"),
            "http://assets.betty.docker/data-api-exports/data-api/a-data-api-abc.zip"
        );
    }

    /// the_package_name_matches_json_compilers so the compile summary names the right file.
    #[test]
    fn the_package_name_matches_json_compilers() {
        assert_eq!(package_name(APP, "abc123def456"), format!("{APP}-data-api-abc123def456.zip"));
    }

    const MANIFEST: &str = "[workspace]\nresolver = \"2\"\nmembers = [\n    # shared\n    \"crates/errors\",\n    \"crates/entities\",\n    \"crates/gateway\",\n]\n\n[workspace.dependencies]\nwit-bindgen = \"0.63.0\"\n\n[patch.crates-io]\nfutures-timer = { path = \"patches/futures-timer\" }\n\n[profile.release.package.entities]\nopt-level = 0\n";

    /// the_source_workspace_builds_only_entities_with_graphilys_versions_and_profiles keeps the rest of the manifest.
    #[test]
    fn the_source_workspace_builds_only_entities_with_graphilys_versions_and_profiles() {
        let cut = entities_workspace(MANIFEST).expect("cut down");
        assert!(cut.contains("members = [\"crates/entities\"]\n"));
        assert!(!cut.contains("crates/gateway") && !cut.contains("crates/errors"));
        for kept in ["resolver = \"2\"", "wit-bindgen = \"0.63.0\"", "futures-timer = { path", "[profile.release.package.entities]"] {
            assert!(cut.contains(kept), "{kept} is kept");
        }
        assert!(entities_workspace("[workspace]\n").is_err(), "a manifest without members is refused");
    }

    /// source_builds_land_in_source_target drops only the target-dir line.
    #[test]
    fn source_builds_land_in_source_target() {
        let config = "[target.wasm32-wasip2]\nrustflags = [\"-C\", \"panic=abort\"]\n\n[build]\ntarget-dir = \"/tmp/cargo-targets/static-graphily\"\n";
        let cut = without_target_dir(config);
        assert!(!cut.contains("target-dir"));
        assert!(cut.contains("rustflags = [\"-C\", \"panic=abort\"]") && cut.contains("[build]"));
    }

    /// build_entities_pushes_where_the_chart_pulls_entities_from with the layer type hosts accept.
    #[test]
    fn build_entities_pushes_where_the_chart_pulls_entities_from() {
        let script = build_entities_sh();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("cargo build --release --target wasm32-wasip2 --features wasm-component -p entities"));
        assert!(script.contains(&format!(
            r#"oras push "$REGISTRY/graphily/entities:$TAG" "entities.wasm:{WASM_LAYER}" "$@""#
        )));
        assert!(!script.contains("@WASM_LAYER@"));
    }

    /// the_source_has_the_shared_crate_and_the_apps_generated_code writes a workspace cargo can build.
    #[test]
    fn the_source_has_the_shared_crate_and_the_apps_generated_code() {
        let tmp = std::env::temp_dir().join(format!("kompilre-export-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (root, out) = (tmp.join("repo"), tmp.join("source"));
        for (path, content) in [
            ("Cargo.toml", MANIFEST),
            (".cargo/config.toml", "[build]\ntarget-dir = \"/tmp/x\"\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.96.0\"\n"),
            ("patches/futures-timer/Cargo.toml", "[package]\n"),
            ("crates/entities/Cargo.toml", "[package]\nname = \"entities\"\n"),
            ("crates/entities/src/lib.rs", "// shared\n"),
            ("crates/entities/wit/world.wit", "package graphily:entities;\n"),
            ("crates/entities/.wash/config.yaml", "build: {}\n"),
            ("crates/entities/generated/mod.rs", "// another app's code\n"),
        ] {
            write_file(&root.join(path), content).expect("fixture");
        }
        let files = vec![
            ("mod.rs".to_string(), "// this app\n".to_string()),
            ("user.rs".to_string(), "// user model\n".to_string()),
            ("schema.json".to_string(), r#"{"app_id":"a"}"#.to_string()),
        ];

        write_source(&out, &files, &root).expect("source written");

        let read = |p: &str| std::fs::read_to_string(out.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        assert!(read("Cargo.toml").contains("members = [\"crates/entities\"]"));
        assert!(!read(".cargo/config.toml").contains("target-dir"));
        assert_eq!(read("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.96.0\"\n");
        assert!(out.join("patches/futures-timer/Cargo.toml").exists());
        assert_eq!(read("crates/entities/src/lib.rs"), "// shared\n");
        assert!(out.join("crates/entities/wit/world.wit").exists());
        assert_eq!(read("crates/entities/generated/mod.rs"), "// this app\n", "the app's code, not the repo's");
        assert_eq!(read("crates/entities/generated/user.rs"), "// user model\n");
        assert_eq!(read("schema.json"), "{\n  \"app_id\": \"a\"\n}");
        assert!(!out.join("crates/entities/.wash").exists(), "no build config pointing at Graphily's paths");
        assert!(!out.join("Cargo.lock").exists(), "no lockfile to ship, none invented");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
