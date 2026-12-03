// SPDX-License-Identifier: GPL-3.0-only

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use cosmic_files::config::TransferCacheConfig;
use cosmic_files::operation::{Controller, Operation};
use tokio::sync::Mutex as TokioMutex;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let hdd_root = args
        .windows(2)
        .find(|w| w[0] == "--hdd")
        .map(|w| PathBuf::from(&w[1]));
    let size_mb: usize = args
        .windows(2)
        .find(|w| w[0] == "--size-mb")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(128);
    let small_count: usize = args
        .windows(2)
        .find(|w| w[0] == "--small-count")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(500);

    let nvme_temp = tempfile::tempdir().expect("nvme tempdir");
    struct BenchCleanup(Option<PathBuf>);
    impl Drop for BenchCleanup {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_dir_all(p);
            }
        }
    }
    let dst_base = match &hdd_root {
        Some(root) => {
            let p = root.join(".cosmic_files_bench_tmp");
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("mkdir hdd bench");
            p
        }
        None => nvme_temp.path().to_path_buf(),
    };
    let _hdd_cleanup = BenchCleanup(hdd_root.as_ref().map(|_| dst_base.clone()));

    let src_dir = nvme_temp.path().join("src");
    let dst_legacy = dst_base.join("dst_legacy");
    let dst_pipelined = dst_base.join("dst_pipelined");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::create_dir_all(&dst_legacy).expect("mkdir dst_legacy");
    fs::create_dir_all(&dst_pipelined).expect("mkdir dst_pipelined");

    println!("Benchmarking {size_mb} MiB large file + {small_count}x4K small files");
    println!("Source:      {}", src_dir.display());
    println!("Destination: {}", dst_base.display());

    let src_file = src_dir.join("payload.bin");
    {
        let mut f = fs::File::create(&src_file).expect("create payload");
        let block = vec![0x5Au8; 1024 * 1024];
        for _ in 0..size_mb {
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
        ram_budget_mb: 4096,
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

        let legacy_mbps = size_mb as f64 / legacy_dt.as_secs_f64();
        let pipe_mbps = size_mb as f64 / pipe_dt.as_secs_f64();
        println!(
            "Write Legacy 128 KiB ({size_mb} MiB):    {:.2} s ({:.1} MB/s)",
            legacy_dt.as_secs_f64(),
            legacy_mbps
        );
        println!(
            "Write Pipelined 4 GiB ({size_mb} MiB):   {:.2} s ({:.1} MB/s)",
            pipe_dt.as_secs_f64(),
            pipe_mbps
        );

        // Read benchmark: WD HDD -> NVMe /tmp
        let read_dst_legacy = nvme_temp.path().join("read_dst_legacy");
        let read_dst_pipelined = nvme_temp.path().join("read_dst_pipelined");
        fs::create_dir_all(&read_dst_legacy).expect("mkdir read_dst_legacy");
        fs::create_dir_all(&read_dst_pipelined).expect("mkdir read_dst_pipelined");
        let hdd_src = dst_pipelined.join("payload.bin");

        let tr0 = Instant::now();
        Operation::Copy {
            paths: vec![hdd_src.clone()],
            to: read_dst_legacy,
        }
        .perform_with_cache(&msg_tx, Controller::default(), legacy_cfg)
        .await
        .expect("read legacy copy");
        let read_legacy_dt = tr0.elapsed();

        let tr1 = Instant::now();
        Operation::Copy {
            paths: vec![hdd_src],
            to: read_dst_pipelined,
        }
        .perform_with_cache(&msg_tx, Controller::default(), pipelined_cfg)
        .await
        .expect("read pipelined copy");
        let read_pipe_dt = tr1.elapsed();

        println!(
            "Read Legacy 128 KiB ({size_mb} MiB):     {:.2} s ({:.1} MB/s)",
            read_legacy_dt.as_secs_f64(),
            size_mb as f64 / read_legacy_dt.as_secs_f64()
        );
        println!(
            "Read Pipelined 4 GiB ({size_mb} MiB):    {:.2} s ({:.1} MB/s)",
            read_pipe_dt.as_secs_f64(),
            size_mb as f64 / read_pipe_dt.as_secs_f64()
        );
        assert_eq!(
            fs::metadata(dst_legacy.join("payload.bin")).unwrap().len(),
            (size_mb as u64) * 1024 * 1024
        );
        assert_eq!(
            fs::metadata(dst_pipelined.join("payload.bin"))
                .unwrap()
                .len(),
            (size_mb as u64) * 1024 * 1024
        );

        let small_src = nvme_temp.path().join("small_src");
        let small_dst_legacy = dst_base.join("small_dst_legacy");
        let small_dst_batched = dst_base.join("small_dst_batched");
        fs::create_dir_all(&small_src).expect("mkdir small_src");
        fs::create_dir_all(&small_dst_legacy).expect("mkdir small_dst_legacy");
        fs::create_dir_all(&small_dst_batched).expect("mkdir small_dst_batched");
        let small_buf = vec![0x33u8; 4096];
        for i in 0..small_count {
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
            "Small {small_count}x4K Legacy:  {:.2} ms",
            small_legacy_dt.as_secs_f64() * 1000.0
        );
        println!(
            "Small {small_count}x4K Batched: {:.2} ms",
            small_batched_dt.as_secs_f64() * 1000.0
        );
    });
}
