// SPDX-License-Identifier: GPL-3.0-only

use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use cosmic_files::config::TransferCacheConfig;
use cosmic_files::operation::{Controller, Operation};
use tokio::sync::Mutex as TokioMutex;

fn main() {
    let temp = tempfile::tempdir().expect("tempdir");
    let src_dir = temp.path().join("src");
    let dst_legacy = temp.path().join("dst_legacy");
    let dst_pipelined = temp.path().join("dst_pipelined");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::create_dir_all(&dst_legacy).expect("mkdir dst_legacy");
    fs::create_dir_all(&dst_pipelined).expect("mkdir dst_pipelined");

    // 128 MiB test file
    let file_size_mb = 128usize;
    let src_file = src_dir.join("payload_128m.bin");
    {
        let mut f = fs::File::create(&src_file).expect("create payload");
        let block = vec![0x5Au8; 1024 * 1024];
        for _ in 0..file_size_mb {
            f.write_all(&block).expect("write payload");
        }
        f.sync_all().expect("sync payload");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    let compio_rt = compio::runtime::RuntimeBuilder::new()
        .build()
        .expect("compio rt");

    let legacy_cfg = TransferCacheConfig {
        ram_budget_mb: 0,
        chunk_size_kb: 128,
        enable_read_ahead: false,
        enable_small_file_batching: false,
    };

    let pipelined_cfg = TransferCacheConfig {
        ram_budget_mb: 512,
        chunk_size_kb: 4096,
        enable_read_ahead: true,
        enable_small_file_batching: true,
    };

    let _guard = rt.enter();
    compio_rt.block_on(async {
        let (tx, _rx) = cosmic::iced::futures::channel::mpsc::channel(64);
        let msg_tx = Arc::new(TokioMutex::new(tx));

        let t0 = Instant::now();
        Operation::Copy {
            paths: vec![src_file.clone()],
            to: dst_legacy.clone(),
        }
        .perform_with_cache(&msg_tx, Controller::default(), legacy_cfg)
        .await
        .expect("legacy copy");
        let legacy_dt = t0.elapsed();

        let t1 = Instant::now();
        Operation::Copy {
            paths: vec![src_file.clone()],
            to: dst_pipelined.clone(),
        }
        .perform_with_cache(&msg_tx, Controller::default(), pipelined_cfg)
        .await
        .expect("pipelined copy");
        let pipe_dt = t1.elapsed();

        let legacy_mbps = file_size_mb as f64 / legacy_dt.as_secs_f64();
        let pipe_mbps = file_size_mb as f64 / pipe_dt.as_secs_f64();
        println!(
            "Legacy 128 KiB:    {:.2} ms ({:.1} MB/s)",
            legacy_dt.as_secs_f64() * 1000.0,
            legacy_mbps
        );
        println!(
            "Pipelined 4 MiB:   {:.2} ms ({:.1} MB/s)",
            pipe_dt.as_secs_f64() * 1000.0,
            pipe_mbps
        );
        assert_eq!(
            fs::read(dst_legacy.join("payload_128m.bin")).unwrap().len(),
            file_size_mb * 1024 * 1024
        );
        assert_eq!(
            fs::read(dst_pipelined.join("payload_128m.bin"))
                .unwrap()
                .len(),
            file_size_mb * 1024 * 1024
        );

        // 500 small files (4 KiB each) batch benchmark
        let small_src = temp.path().join("small_src");
        let small_dst_legacy = temp.path().join("small_dst_legacy");
        let small_dst_batched = temp.path().join("small_dst_batched");
        fs::create_dir_all(&small_src).expect("mkdir small_src");
        fs::create_dir_all(&small_dst_legacy).expect("mkdir small_dst_legacy");
        fs::create_dir_all(&small_dst_batched).expect("mkdir small_dst_batched");
        let small_buf = vec![0x33u8; 4096];
        for i in 0..500 {
            fs::write(small_src.join(format!("f_{i:04}.bin")), &small_buf).expect("write small");
        }

        let ts0 = Instant::now();
        Operation::Copy {
            paths: vec![small_src.clone()],
            to: small_dst_legacy,
        }
        .perform_with_cache(&msg_tx, Controller::default(), legacy_cfg)
        .await
        .expect("legacy small copy");
        let small_legacy_dt = ts0.elapsed();

        let ts1 = Instant::now();
        Operation::Copy {
            paths: vec![small_src],
            to: small_dst_batched,
        }
        .perform_with_cache(&msg_tx, Controller::default(), pipelined_cfg)
        .await
        .expect("batched small copy");
        let small_batched_dt = ts1.elapsed();

        println!(
            "Small 500x4K Legacy:  {:.2} ms",
            small_legacy_dt.as_secs_f64() * 1000.0
        );
        println!(
            "Small 500x4K Batched: {:.2} ms",
            small_batched_dt.as_secs_f64() * 1000.0
        );
    });
}
