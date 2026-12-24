//! Microbenchmarks for glob compilation and path matching.

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use std::path::{Path, PathBuf};
use zaz_watch::PatternSet;

fn patterns() -> (Vec<String>, Vec<String>) {
    let include = vec![
        "**/*.rs".to_string(),
        "**/*.go".to_string(),
        "**/*.ts".to_string(),
        "**/*.tsx".to_string(),
        "**/*.md".to_string(),
        "Cargo.toml".to_string(),
    ];
    let exclude = vec![
        "**/vendor/**".to_string(),
        "**/node_modules/**".to_string(),
        "**/target/**".to_string(),
    ];
    (include, exclude)
}

/// The directory the patterns are relative to. The watcher reports absolute paths under it.
const ROOT: &str = "/home/dev/project";

/// A mix of matching and excluded paths so the matcher exercises both the
/// include and exclude sets rather than short-circuiting on one branch.
fn paths() -> Vec<PathBuf> {
    vec![
        Path::new(ROOT).join("src/main.rs"),
        Path::new(ROOT).join("crates/zaz-watch/src/glob.rs"),
        Path::new(ROOT).join("web/app/index.tsx"),
        Path::new(ROOT).join("backend/server.go"),
        Path::new(ROOT).join("docs/guide.md"),
        Path::new(ROOT).join("Cargo.toml"),
        Path::new(ROOT).join("vendor/pkg/mod.go"),
        Path::new(ROOT).join("web/node_modules/react/index.ts"),
        Path::new(ROOT).join("target/debug/build.rs"),
        Path::new(ROOT).join("README.txt"),
    ]
}

fn bench_glob(c: &mut Criterion) {
    let (include, exclude) = patterns();

    c.bench_function("compile", |b| {
        b.iter(|| {
            PatternSet::new(black_box(&include), black_box(&exclude), Path::new(ROOT)).unwrap()
        })
    });

    let set = PatternSet::new(&include, &exclude, Path::new(ROOT)).unwrap();
    let paths = paths();
    c.bench_function("matches", |b| {
        b.iter(|| {
            let mut hits = 0usize;
            for path in &paths {
                if set.matches(black_box(path)) {
                    hits += 1;
                }
            }
            hits
        })
    });
}

criterion_group!(benches, bench_glob);
criterion_main!(benches);
