//! Times the stages of reading a pack: `cargo run --release -p butter-store
//! --example read_pack -- PACK`.
use std::io::Read;
use std::time::Instant;

use butter_store::pack::{self, Entry, Limits};

fn main() {
    let path = std::env::args().nth(1).expect("a pack file");
    let limits = Limits {
        max_pack_bytes: u64::MAX,
        ..Limits::default()
    };

    let start = Instant::now();
    let mut raw = Vec::new();
    zstd::Decoder::new(std::fs::File::open(&path).unwrap())
        .unwrap()
        .read_to_end(&mut raw)
        .unwrap();
    println!(
        "decompress only: {:.2}s for {} MB",
        start.elapsed().as_secs_f64(),
        raw.len() >> 20
    );

    let start = Instant::now();
    let hash = blake3::hash(&raw);
    println!(
        "blake3 of it all: {:.2}s ({})",
        start.elapsed().as_secs_f64(),
        &hash.to_hex()[..8]
    );
    drop(raw);

    let start = Instant::now();
    let (mut objects, mut bytes) = (0u64, 0u64);
    pack::read(std::fs::File::open(&path).unwrap(), &limits, |entry| {
        if let Entry::Object { body, .. } = entry {
            objects += 1;
            bytes += body.len() as u64;
        }
        Ok(())
    })
    .unwrap();
    println!(
        "pack::read: {:.2}s for {objects} objects, {} MB",
        start.elapsed().as_secs_f64(),
        bytes >> 20
    );
}
