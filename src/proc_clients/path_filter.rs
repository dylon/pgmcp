//! Attribution-relevance filter for the reactive file-event ingest (ADR-022).
//!
//! `client_file_events` exists to record **which agent edited which file in which
//! project**. Before this filter the `preload`/`ebpf`/`proc_fd` subtree-capture
//! sources recorded *every* `open`/`write` a client's process subtree made — and
//! a `cargo build` / `npm install` writes hundreds of thousands of build
//! artifacts (`target/**/*.rlib`, `node_modules/**`, `.git/**`). A 2026-07-20
//! profile of the live table found **98.2 %** of its 17 M rows (7.5 GB, 16 % of
//! the whole database) was exactly this churn: high volume, **zero attribution
//! value** (the compiler wrote it, not the agent), and the dominant driver of the
//! table's disk cost. It also *defeats the table's purpose* — a query for "what is
//! this agent working on" drowns in object files.
//!
//! [`is_attribution_relevant`] rejects that noise at the **producer boundary** —
//! before an event enters the bounded, drop-on-full ingest channel — so a build
//! flood can neither evict real source-edit events from the buffer nor reach the
//! DB. It is deliberately a **fast, allocation-free** component/extension scan
//! rather than a per-event `.gitignore` parse, because it runs on the hot path
//! (thousands of events/second during a build). The indexer's `WalkParallel`
//! still applies full `.gitignore` semantics for *search* indexing
//! ([`crate::indexer::scanner`]); this is the ingest-hot-path analogue that agrees
//! on the common artifact conventions.
//!
//! The `client_hook` source — an agent's **deliberate** `Read`/`Edit`/`Write`
//! tool call, arriving via `POST /api/client/file_event` — never flows through
//! this filter: those touches are attribution-relevant by construction (the agent
//! chose the file), and they are low-volume (≈9 K rows vs. 15 M from `preload`).

/// A generated / build / vendored directory name — never an agent's authored
/// source. A path is rejected when any of its `/`-separated components equals one
/// of these (exact component match, so `.github/` is *not* caught by `.git`).
///
/// The set is a superset of the patterns that accounted for 98.2 % of the live
/// `client_file_events` table in the 2026-07-20 profile. Deliberately conservative
/// — ambiguous names that frequently hold authored source (`bin`, `obj`, `out`,
/// `lib`, `src`) are excluded so the filter never drops real work.
#[inline]
fn is_artifact_dir(component: &str) -> bool {
    matches!(
        component,
        // Rust
        "target" | ".cargo" | ".rustup"
        // JS / TS / web
        | "node_modules" | "dist" | ".next" | ".nuxt" | ".svelte-kit"
        | ".angular" | ".parcel-cache" | ".turbo" | "bower_components"
        // Python
        | "__pycache__" | ".venv" | "venv" | ".pytest_cache" | ".mypy_cache"
        | ".ruff_cache" | ".tox" | ".eggs"
        // JVM / Gradle / Maven
        | ".gradle" | ".m2"
        // Haskell / Elm / Elixir / OCaml / Dart
        | "elm-stuff" | ".stack-work" | "_build" | ".dart_tool"
        // VCS internals & IaC / editor caches
        | ".git" | ".svn" | ".hg" | ".terraform" | ".idea" | ".ccls-cache"
        // Generic build / coverage output
        | "build" | "cmake-build-debug" | "cmake-build-release" | "coverage"
        | ".cache" | "vendor"
    )
}

/// A compiled / generated artifact extension (the substring after the final `.`
/// of the last path component). Excludes ambiguous extensions that double as
/// source (`.d` = D language, `.bc` = niche) — those are caught by their
/// artifact *directory* (`target/`) in practice, so omitting them here costs
/// nothing while protecting real source from a false drop.
#[inline]
fn is_artifact_ext(ext: &str) -> bool {
    matches!(
        ext,
        "o" | "rlib"
            | "rmeta"
            | "so"
            | "a"
            | "dylib"
            | "dll"
            | "class"
            | "pyc"
            | "pyo"
            | "obj"
            | "incremental"
            | "gcda"
            | "gcno"
            | "profraw"
            | "nib"
            | "ko"
            | "elf"
    )
}

/// The extension of the final path component, or `None` when the basename has no
/// `.` (or the `.` is a leading dotfile marker, e.g. `.gitignore` → no extension).
#[inline]
fn final_extension(path: &str) -> Option<&str> {
    let basename = match path.rsplit_once('/') {
        Some((_, base)) => base,
        None => path,
    };
    // `rsplit_once('.')` on ".gitignore" yields ("", "gitignore"); a leading-dot
    // basename with no other dot is a dotfile, not an extension.
    match basename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => Some(ext),
        _ => None,
    }
}

/// Whether a file-touch on `path` is worth recording as agent attribution.
///
/// Returns `false` for build/vendored-directory churn and compiled-artifact
/// extensions (the ~98 % noise), `true` for authored source, configuration, and
/// documentation. Pure and allocation-free — safe on the ingest hot path.
pub fn is_attribution_relevant(path: &str) -> bool {
    for component in path.split('/') {
        if is_artifact_dir(component) {
            return false;
        }
    }
    match final_extension(path) {
        Some(ext) => !is_artifact_ext(ext),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_authored_source_and_config_and_docs() {
        for p in [
            "/home/dylon/Workspace/f1r3fly.io/pgmcp/src/proc_clients/ingest.rs",
            "/home/dylon/Workspace/proj/main.py",
            "/home/dylon/Workspace/proj/app/index.ts",
            "/home/dylon/Workspace/proj/README.md",
            "/home/dylon/Workspace/proj/Cargo.toml",
            "/home/dylon/Workspace/proj/Cargo.lock",
            "/home/dylon/Workspace/proj/Makefile",
            "/home/dylon/Workspace/proj/.github/workflows/ci.yml", // .github != .git
            "/home/dylon/Workspace/proj/src/bin/tool.rs",          // `bin` is not artifact
            "/home/dylon/Workspace/proj/lib/thing.rs",             // `lib` is not artifact
        ] {
            assert!(is_attribution_relevant(p), "should keep: {p}");
        }
    }

    #[test]
    fn drops_build_artifact_directories() {
        for p in [
            "/home/dylon/Workspace/proj/target/debug/deps/foo.rlib",
            "/home/dylon/Workspace/proj/target/release/build/x/out",
            "/home/dylon/Workspace/proj/node_modules/react/index.js",
            "/home/dylon/Workspace/proj/.git/objects/ab/cdef",
            "/home/dylon/Workspace/proj/frontend/dist/bundle.js",
            "/home/dylon/Workspace/proj/.next/server/pages.js",
            "/home/dylon/Workspace/proj/__pycache__/mod.cpython-311.pyc",
            "/home/dylon/Workspace/proj/.venv/lib/python3.11/site.py",
            "/home/dylon/Workspace/proj/.gradle/caches/x.bin",
            "/home/dylon/.cargo/registry/src/crate/lib.rs",
            "/home/dylon/Workspace/proj/vendor/github.com/x/y.go",
        ] {
            assert!(!is_attribution_relevant(p), "should drop: {p}");
        }
    }

    #[test]
    fn drops_compiled_artifact_extensions_anywhere() {
        for p in [
            "/home/dylon/Workspace/proj/x.o",
            "/home/dylon/Workspace/proj/libfoo.so",
            "/home/dylon/Workspace/proj/Main.class",
            "/home/dylon/Workspace/proj/mod.pyc",
            "/home/dylon/Workspace/proj/deps/foo.rmeta",
            "/home/dylon/Workspace/proj/foo.rlib",
        ] {
            assert!(!is_attribution_relevant(p), "should drop: {p}");
        }
    }

    #[test]
    fn dotfiles_have_no_extension() {
        assert_eq!(final_extension("/x/.gitignore"), None);
        assert_eq!(final_extension("/x/.env"), None);
        assert_eq!(final_extension("/x/foo.rs"), Some("rs"));
        assert_eq!(final_extension("/x/foo.tar.gz"), Some("gz"));
        assert_eq!(final_extension("/x/Makefile"), None);
        // A dotfile is authored config, not an artifact:
        assert!(is_attribution_relevant(
            "/home/dylon/Workspace/proj/.gitignore"
        ));
        assert!(is_attribution_relevant("/home/dylon/Workspace/proj/.env"));
    }

    #[test]
    fn component_match_is_exact_not_prefix() {
        // `.github`, `targeted`, `buildinfo.rs` must NOT be caught by
        // `.git`/`target`/`build`.
        assert!(is_attribution_relevant("/w/p/.github/dependabot.yml"));
        assert!(is_attribution_relevant("/w/p/targeted/notes.md"));
        assert!(is_attribution_relevant("/w/p/src/buildinfo.rs"));
    }
}
