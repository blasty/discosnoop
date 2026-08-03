//! Bake the browser player into the binary.
//!
//! Same arrangement as shellglass: `player/player.ts` is the source, and the binary
//! embeds the compiled `player.js` via `include_str!(concat!(env!("OUT_DIR"),
//! "/player.js"))`. With a local toolchain (`npm ci` in `player/`) we compile fresh;
//! otherwise we fall back to the committed `player/dist/player.js`, so `cargo build`
//! works on a host with no Node at all.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR set by cargo"));
    let dest = out_dir.join("player.js");
    let committed = Path::new("player/dist/player.js");

    println!("cargo:rerun-if-changed=player/player.ts");
    println!("cargo:rerun-if-changed=player/tsconfig.json");
    println!("cargo:rerun-if-changed=player/dist/player.js");

    // Call TypeScript's JS entry point directly rather than npm's platform-specific
    // shims. Paths are relative to the repo root — no `current_dir`.
    let tsc = Path::new("player/node_modules/typescript/bin/tsc");
    if tsc.exists() {
        let ok = Command::new("node")
            .arg(tsc)
            .args(["-p", "player", "--outDir"])
            .arg(&out_dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && dest.exists() {
            return;
        }
        // A failing toolchain must not silently bake the stale committed dist — the
        // local edit would vanish with no sign of it.
        println!(
            "cargo:warning=player tsc failed — baking the committed player/dist/player.js, \
             which does NOT include local player.ts changes"
        );
    }

    std::fs::copy(committed, &dest).unwrap_or_else(|e| {
        panic!(
            "no local tsc and cannot read committed {}: {e} — run `npm ci && npm run build` in player/",
            committed.display()
        )
    });
}
