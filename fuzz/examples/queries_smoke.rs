//! The `queries` target on random programs, on stable and without
//! libFuzzer (SPEC §105.4): `cargo run --release --example queries_smoke
//! -- <programs> [<seed>]`. A program that fails, or runs past a minute,
//! is written to `artifacts/queries/smoke-<seed>-<n>`, which the target
//! replays: `cargo +nightly fuzz run queries <file>`. At the end it prints
//! how often each kind of step ran and which plans came up. Build it with
//! `RUSTFLAGS="--cfg fuzzing"`, as `cargo fuzz` builds the targets: it
//! skips the flush of every commit (SPEC §55.1).
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use trunkdb_fuzz::queries::{Ran, STEP_NAMES, run};

/// The program running, since when, and its bytes: what the watchdog
/// keeps if it hangs.
type Current = Arc<Mutex<(usize, Instant, Vec<u8>)>>;

fn main() {
    if !cfg!(fuzzing) {
        eprintln!(
            "built without --cfg fuzzing: every commit is flushed, and a run is about 40× slower \
             (RUSTFLAGS=\"--cfg fuzzing\", as cargo fuzz sets it)"
        );
    }
    let mut args = std::env::args().skip(1);
    let programs: usize = args.next().map_or(1000, |n| n.parse().expect("a count"));
    let seed: u64 = args
        .next()
        .map_or(0x0105_F0CC_0105_F0CC, |s| s.parse().expect("a seed"));
    let mut rng = seed | 1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    // A hang is a finding too: a program running past a minute is kept
    // and the run ends, as libFuzzer's timeout would end it.
    let current: Current = Arc::new(Mutex::new((0, Instant::now(), Vec::new())));
    let watched = Arc::clone(&current);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let (n, since, input) = &*watched.lock().unwrap();
            if since.elapsed() > Duration::from_secs(60) {
                let file = keep(seed, *n, input);
                eprintln!("program {n} of seed {seed} hangs: {}", file.display());
                std::process::exit(2);
            }
        }
    });
    let mut total = Ran::default();
    let started = Instant::now();
    for n in 0..programs {
        // A program stops where its bytes do, and the prelude alone takes
        // up to about 6 KB: 4 to 20 KB leave room for the 64 steps.
        let len = 4096 + (next() % 16384) as usize;
        let input: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        *current.lock().unwrap() = (n, Instant::now(), input.clone());
        match catch_unwind(AssertUnwindSafe(|| run(&input))) {
            Ok(ran) => {
                for (all, one) in total.steps.iter_mut().zip(ran.steps) {
                    *all += one;
                }
                total.plans.extend(ran.plans);
                total.answered += ran.answered;
                total.aggregated += ran.aggregated;
                total.unique_indexes += ran.unique_indexes;
                total.refused_duplicates += ran.refused_duplicates;
                total.reported += ran.reported;
                total.custom += ran.custom;
                total.regexes += ran.regexes;
                total.folds += ran.folds;
                total.against_now += ran.against_now;
                total.live_now += ran.live_now;
                total.live_events += ran.live_events;
                total.live_sorted += ran.live_sorted;
                total.distinct_and_ends += ran.distinct_and_ends;
                total.unwound += ran.unwound;
                total.cut_groups += ran.cut_groups;
                total.live_sorted_events += ran.live_sorted_events;
                total.windows += ran.windows;
                total.windows_refused += ran.windows_refused;
                total.live_rows += ran.live_rows;
                total.excepted += ran.excepted;
                total.upserted_fields += ran.upserted_fields;
                total.upsert_fields_inserted += ran.upsert_fields_inserted;
                total.batch_fields += ran.batch_fields;
                total.batch_fields_committed += ran.batch_fields_committed;
                total.batch_fields_skipped += ran.batch_fields_skipped;
                total.batch_upserts += ran.batch_upserts;
                total.batch_upserts_inserted += ran.batch_upserts_inserted;
                total.batch_upserts_failed += ran.batch_upserts_failed;
                for (total, ran) in total
                    .batch_fields_failed
                    .iter_mut()
                    .zip(ran.batch_fields_failed)
                {
                    *total += ran;
                }
            }
            Err(_) => {
                let file = keep(seed, n, &input);
                eprintln!("program {n} of seed {seed} failed: {}", file.display());
                std::process::exit(1);
            }
        }
    }
    let took = started.elapsed();
    println!(
        "{programs} programs in {:.1} s, {:.0} a second",
        took.as_secs_f64(),
        programs as f64 / took.as_secs_f64()
    );
    for (name, n) in STEP_NAMES.iter().zip(total.steps) {
        println!("  {name:14} {n}");
    }
    println!("  answered from entries (§106.5): {}", total.answered);
    println!("  aggregated from entries (§107.5): {}", total.aggregated);
    println!("  unique indexes made (§119): {}", total.unique_indexes);
    println!(
        "  refused as duplicates (§119): {}",
        total.refused_duplicates
    );
    println!("  reported changed (§135): {}", total.reported);
    println!("  custom conditions (§136): {}", total.custom);
    println!("  regex conditions (§169): {}", total.regexes);
    println!("  paths in a fold (§214): {}", total.folds);
    println!(
        "  comparisons with the clock (§203): {}, live queries and aggregates with one (§204) {}",
        total.against_now, total.live_now
    );
    println!("  live query events (§138): {}", total.live_events);
    println!(
        "  sorted live queries (§145): {}, {} events",
        total.live_sorted, total.live_sorted_events
    );
    println!(
        "  windows (§139): {}, {} refused beside a sort, skip or limit",
        total.windows, total.windows_refused
    );
    println!("  live aggregate rows (§139): {}", total.live_rows);
    println!("  reads with an except (§143): {}", total.excepted);
    println!(
        "  count_distinct, first and last columns (§146): {}",
        total.distinct_and_ends
    );
    println!("  aggregates unwinding (§147): {}", total.unwound);
    println!("  group fields cut (§210, §209.6): {}", total.cut_groups);
    println!(
        "  upsert_fields (§144): {}, {} inserting",
        total.upserted_fields, total.upsert_fields_inserted
    );
    println!(
        "  update_fields ops in batches (§144): {}, in {} batches committed",
        total.batch_fields, total.batch_fields_committed
    );
    println!(
        "    failing on a missing id {}, an operator {}, a duplicate {}; after an earlier op {}",
        total.batch_fields_failed[0],
        total.batch_fields_failed[1],
        total.batch_fields_failed[2],
        total.batch_fields_skipped
    );
    println!(
        "  upsert_fields ops in batches (§175): {}, {} inserting, {} failing as the model says",
        total.batch_upserts, total.batch_upserts_inserted, total.batch_upserts_failed
    );
    println!("plans:");
    for plan in &total.plans {
        println!("  {plan}");
    }
}

/// Writes a failing program where the target can replay it.
fn keep(seed: u64, n: usize, input: &[u8]) -> PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("artifacts/queries");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("smoke-{seed}-{n}"));
    std::fs::write(&file, input).unwrap();
    file
}
