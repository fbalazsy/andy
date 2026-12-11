//! CLI & live ARM64 kernel benchmark runner for `omandy-kernel`.

use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::kernel_fs::prefetch_cold_start_files;
use andy_kernel::kernel_gpu::DmabufSwapchainPool;
use andy_kernel::kernel_mm::ThpArena;
use andy_kernel::kernel_sched::{get_sched_attr, profile_for_role, ThreadRole};
use std::env;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("probe") => {
            let caps = HardwareCapabilities::discover_live();
            println!("{}", serde_json::to_string_pretty(&caps).unwrap());
            ExitCode::SUCCESS
        }
        Some("bench") => {
            run_kernel_benchmarks();
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("omandy-kernel {} — Phone-agnostic Linux kernel & mesh engine\nUsage:\n  omandy-kernel probe\n  omandy-kernel bench", env!("CARGO_PKG_VERSION"));
            ExitCode::from(2)
        }
    }
}

fn run_kernel_benchmarks() {
    let caps = HardwareCapabilities::discover_live();
    let sched = get_sched_attr(0).expect("live SYS_sched_getattr");
    let comp_prof = profile_for_role(ThreadRole::CompositorCritical, &caps.cpu_topology);
    let bg_prof = profile_for_role(ThreadRole::BackgroundBuildOrAgent, &caps.cpu_topology);

    println!("=== OMANDY FUSION KERNEL LAYER BENCHMARK (LIVE ARM64 KERNEL) ===");
    println!(
        "Host: arch={}, cores={}, eff={:?}, perf={:?}, prime={:?}, sched_attr_size={}",
        caps.arch,
        caps.cpu_topology.total_cores,
        caps.cpu_topology.efficiency_cpus,
        caps.cpu_topology.performance_cpus,
        caps.cpu_topology.prime_cpus,
        sched.size
    );
    println!(
        "Dynamic roles: Compositor uclamp_min={} on {:?} | BackgroundBuild uclamp_max={} on {:?}",
        comp_prof.uclamp_min, comp_prof.target_cpus, bg_prof.uclamp_max, bg_prof.target_cpus
    );

    // 1. 4 KiB page-stride vs 2 MiB MADV_HUGEPAGE (THP) random stride walk on 32 MiB arena
    let arena_sz = 32 * 1024 * 1024;
    let steps = 250_000usize;
    let mut a_4k = ThpArena::allocate(arena_sz, false).unwrap();
    let mut a_thp = ThpArena::allocate(arena_sz, true).unwrap();
    // Fault both arenas into RAM before timing TLB walk.
    for p in (0..arena_sz).step_by(4096) {
        a_4k.as_mut_slice()[p] = (p & 0xff) as u8;
        a_thp.as_mut_slice()[p] = (p & 0xff) as u8;
    }

    let walk = |buf: &[u8]| -> (f64, u64) {
        let mask = (buf.len() / 4096) - 1;
        let mut idx = 1usize;
        let mut acc = 0u64;
        let t0 = Instant::now();
        for _ in 0..steps {
            idx = idx.wrapping_mul(1103515245).wrapping_add(12345);
            let off = (idx & mask) * 4096;
            acc = acc.wrapping_add(buf[off] as u64);
        }
        (t0.elapsed().as_secs_f64() * 1000.0, acc)
    };
    let (ms_4k, acc1) = walk(a_4k.as_slice());
    let (ms_thp, acc2) = walk(a_thp.as_slice());
    assert_eq!(acc1, acc2);
    println!(
        "K1 THP MADV_HUGEPAGE (32 MiB random 4K-page walk, 250k lookups): 4K={ms_4k:.2} ms | THP={ms_thp:.2} ms (advised={}, {:.2}x)",
        a_thp.hugepage_advised(),
        ms_4k / ms_thp.max(0.01)
    );

    // 2. Parallel posix_fadvise(WILLNEED) cold-start ELF prefetcher (64 files = 16 MiB)
    let tmp = tempfile::tempdir().unwrap();
    let mut files: Vec<PathBuf> = Vec::new();
    let blob = vec![0x99u8; 256 * 1024];
    for i in 0..64 {
        let p = tmp.path().join(format!("lib_{i:02}.so"));
        fs::write(&p, &blob).unwrap();
        files.push(p);
    }
    let t_pf = Instant::now();
    let rep = prefetch_cold_start_files(&files);
    let pf_ms = t_pf.elapsed().as_secs_f64() * 1000.0;
    let mut sink = vec![0u8; 256 * 1024];
    let t_rd = Instant::now();
    for p in &files {
        let mut f = fs::File::open(p).unwrap();
        let _ = f.read_exact(&mut sink);
    }
    let rd_ms = t_rd.elapsed().as_secs_f64() * 1000.0;
    println!(
        "K2 Parallel posix_fadvise(WILLNEED) ({} files, {:.1} MiB): advise={pf_ms:.2} ms, read={rd_ms:.2} ms ({:.0} MiB/s)",
        rep.files_prefetched,
        rep.total_bytes_advised as f64 / 1_048_576.0,
        (rep.total_bytes_advised as f64 / 1_048_576.0) / (rd_ms / 1000.0).max(0.0001)
    );

    // 3. Pre-allocated Triple-Buffered DMA-BUF Swapchain Pool (10,000 frames @ 1080x2412 RGBA)
    let mut pool = DmabufSwapchainPool::new(3, 1080, 2412, 4);
    let t_pool = Instant::now();
    for f in 1..=10_000u64 {
        let id = pool.acquire_slot(f).unwrap();
        pool.mark_presented(id);
        pool.release_on_fence_signaled(id);
    }
    let pool_us = t_pool.elapsed().as_micros();
    println!(
        "K3 DMA-BUF Swapchain Pool (10,000 frames): {} kernel allocs vs 10,000 unpooled ({:.0}x alloc reduction, {pool_us} us total)",
        pool.kernel_allocations(),
        10_000.0 / pool.kernel_allocations() as f64
    );
}
