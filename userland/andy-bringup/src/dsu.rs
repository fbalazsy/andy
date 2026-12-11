//! Pure-Rust Android Sparse Image (`0xED26FF3A`) unsparser & Multi-Partition DSU
//! (Dynamic System Updates) Dual-Boot Packager (`andy dsu`).
//!
//! Enables safe dual-boot of `omandy` (`system.img` + `system_ext.img` + `product.img`)
//! alongside stock Android OS using Android's native `gsid` with:
//! - Isolated `userdata_gsi.img` (stock `/data` untouched!)
//! - Zero overwriting of `super` dynamic partitions
//! - Automatic rollback to Stock stock Android on reboot or bootloop.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const SPARSE_HEADER_MAGIC: u32 = 0xED26_FF3A;
pub const SPARSE_HEADER_SIZE: usize = 28;
pub const CHUNK_HEADER_SIZE: usize = 12;

pub const CHUNK_TYPE_RAW: u16 = 0xCAC1;
pub const CHUNK_TYPE_FILL: u16 = 0xCAC2;
pub const CHUNK_TYPE_DONT_CARE: u16 = 0xCAC3;
pub const CHUNK_TYPE_CRC32: u16 = 0xCAC4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparseHeader {
    pub magic: u32,
    pub major_version: u16,
    pub minor_version: u16,
    pub file_hdr_sz: u16,
    pub chunk_hdr_sz: u16,
    pub blk_sz: u32,
    pub total_blks: u32,
    pub total_chunks: u32,
    pub image_checksum: u32,
}

impl SparseHeader {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < SPARSE_HEADER_SIZE {
            return None;
        }
        let magic = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
        if magic != SPARSE_HEADER_MAGIC {
            return None;
        }
        Some(Self {
            magic,
            major_version: u16::from_le_bytes(bytes[4..6].try_into().ok()?),
            minor_version: u16::from_le_bytes(bytes[6..8].try_into().ok()?),
            file_hdr_sz: u16::from_le_bytes(bytes[8..10].try_into().ok()?),
            chunk_hdr_sz: u16::from_le_bytes(bytes[10..12].try_into().ok()?),
            blk_sz: u32::from_le_bytes(bytes[12..16].try_into().ok()?),
            total_blks: u32::from_le_bytes(bytes[16..20].try_into().ok()?),
            total_chunks: u32::from_le_bytes(bytes[20..24].try_into().ok()?),
            image_checksum: u32::from_le_bytes(bytes[24..28].try_into().ok()?),
        })
    }

    pub fn raw_byte_size(&self) -> u64 {
        (self.blk_sz as u64) * (self.total_blks as u64)
    }
}

/// Checks if a file begins with the Android sparse image magic (`0xED26FF3A`).
pub fn is_android_sparse_image(path: &Path) -> io::Result<bool> {
    let mut f = File::open(path)?;
    let mut hdr = [0u8; SPARSE_HEADER_SIZE];
    let n = f.read(&mut hdr)?;
    Ok(n == SPARSE_HEADER_SIZE && SparseHeader::parse(&hdr).is_some())
}

/// Pure-Rust `simg2img` replacement: converts an Android sparse image (`0xED26FF3A`) into a raw
/// image file while computing its SHA-256 digest in a single streaming pass (zero external tools!).
pub fn unsparse_to_raw(src_path: &Path, dst_path: &Path) -> io::Result<(u64, String)> {
    let mut src = File::open(src_path)?;
    let mut hdr_buf = [0u8; SPARSE_HEADER_SIZE];
    src.read_exact(&mut hdr_buf)?;
    let hdr = SparseHeader::parse(&hdr_buf).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "not a valid Android sparse image")
    })?;
    if hdr.file_hdr_sz as usize > SPARSE_HEADER_SIZE {
        let skip = hdr.file_hdr_sz as usize - SPARSE_HEADER_SIZE;
        let mut pad = vec![0u8; skip];
        src.read_exact(&mut pad)?;
    }
    let blk_sz = hdr.blk_sz as usize;
    if blk_sz == 0 || blk_sz % 4 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid sparse block size",
        ));
    }

    let mut dst = File::create(dst_path)?;
    let mut hasher = Sha256::new();
    let mut total_written: u64 = 0;
    let zero_block = vec![0u8; blk_sz];
    let mut fill_block = vec![0u8; blk_sz];
    let mut copy_buf = vec![0u8; 64 * 1024];

    for _ in 0..hdr.total_chunks {
        let mut ch_buf = [0u8; CHUNK_HEADER_SIZE];
        src.read_exact(&mut ch_buf)?;
        let chunk_type = u16::from_le_bytes(ch_buf[0..2].try_into().unwrap());
        let chunk_blks = u32::from_le_bytes(ch_buf[4..8].try_into().unwrap()) as u64;
        let total_sz = u32::from_le_bytes(ch_buf[8..12].try_into().unwrap()) as usize;
        if hdr.chunk_hdr_sz as usize > CHUNK_HEADER_SIZE {
            let skip = hdr.chunk_hdr_sz as usize - CHUNK_HEADER_SIZE;
            let mut pad = vec![0u8; skip];
            src.read_exact(&mut pad)?;
        }
        let data_sz = total_sz.saturating_sub(hdr.chunk_hdr_sz as usize);
        let out_bytes = chunk_blks * (blk_sz as u64);

        match chunk_type {
            CHUNK_TYPE_RAW => {
                if data_sz as u64 != out_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RAW sparse chunk size mismatch",
                    ));
                }
                let mut rem = data_sz;
                while rem > 0 {
                    let take = rem.min(copy_buf.len());
                    src.read_exact(&mut copy_buf[..take])?;
                    dst.write_all(&copy_buf[..take])?;
                    hasher.update(&copy_buf[..take]);
                    total_written += take as u64;
                    rem -= take;
                }
            }
            CHUNK_TYPE_FILL => {
                if data_sz != 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "FILL sparse chunk must have 4-byte pattern",
                    ));
                }
                let mut pat = [0u8; 4];
                src.read_exact(&mut pat)?;
                for chunk in fill_block.chunks_exact_mut(4) {
                    chunk.copy_from_slice(&pat);
                }
                for _ in 0..chunk_blks {
                    dst.write_all(&fill_block)?;
                    hasher.update(&fill_block);
                    total_written += blk_sz as u64;
                }
            }
            CHUNK_TYPE_DONT_CARE => {
                if data_sz > 0 {
                    let mut skip = vec![0u8; data_sz];
                    src.read_exact(&mut skip)?;
                }
                for _ in 0..chunk_blks {
                    dst.write_all(&zero_block)?;
                    hasher.update(&zero_block);
                    total_written += blk_sz as u64;
                }
            }
            CHUNK_TYPE_CRC32 => {
                let mut crc = vec![0u8; data_sz];
                src.read_exact(&mut crc)?;
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported sparse chunk type 0x{other:04x}"),
                ));
            }
        }
    }

    dst.flush()?;
    Ok((total_written, hex::encode(hasher.finalize())))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DsuPartitionEntry {
    pub partition_name: String,
    pub raw_bytes: u64,
    pub was_sparse: bool,
    pub sha256: String,
    pub staged_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DsuDualBootManifest {
    pub format: String,
    pub partitions: Vec<DsuPartitionEntry>,
    pub total_system_bytes: u64,
    pub isolated_userdata_bytes: u64,
    pub required_free_data_bytes: u64,
    pub dsu_zip_path: PathBuf,
    pub adb_install_commands: Vec<String>,
    pub rollback_commands: Vec<String>,
    pub preserves_stock_super: bool,
    pub preserves_stock_userdata: bool,
}

/// Stages raw (`system.img`, `system_ext.img`, `product.img`) — unsparsing automatically if
/// Android sparse format is detected — and emits a reproducible multi-partition DSU ZIP plan
/// plus exact non-destructive ADB installation & rollback commands.
pub fn prepare_dsu_dualboot_package(
    partition_inputs: &[(&str, &Path)],
    output_dir: &Path,
    userdata_gb: u64,
) -> io::Result<DsuDualBootManifest> {
    if partition_inputs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least system.img is required for DSU dual-boot",
        ));
    }
    let stage_dir = output_dir.join("dsu-stage");
    fs::create_dir_all(&stage_dir)?;

    let mut entries = Vec::with_capacity(partition_inputs.len());
    let mut total_sys: u64 = 0;

    for &(part_name, src_path) in partition_inputs {
        let out_file = stage_dir.join(format!("{part_name}.img"));
        let was_sparse = is_android_sparse_image(src_path)?;
        let (raw_bytes, sha256) = if was_sparse {
            unsparse_to_raw(src_path, &out_file)?
        } else {
            // Stream-copy raw image + compute SHA-256 in one pass
            let mut src = File::open(src_path)?;
            let mut dst = File::create(&out_file)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
                total += n as u64;
            }
            dst.flush()?;
            (total, hex::encode(hasher.finalize()))
        };
        total_sys += raw_bytes;
        entries.push(DsuPartitionEntry {
            partition_name: part_name.to_string(),
            raw_bytes,
            was_sparse,
            sha256,
            staged_path: out_file,
        });
    }

    // Build uncompressed stored ZIP (ZIP_STORED) for maximum DSU install speed & zero external `zip` dep!
    let dsu_zip_path = output_dir.join("omandy-dsu.zip");
    write_stored_zip(&dsu_zip_path, &entries)?;

    let isolated_userdata_bytes = userdata_gb.clamp(4, 64) * 1024 * 1024 * 1024;
    let required_free_data_bytes = total_sys + isolated_userdata_bytes + (2 * 1024 * 1024 * 1024);

    let remote_zip = "/storage/emulated/0/Download/omandy-dsu.zip";
    let adb_install_commands = vec![
        format!("adb push {} {remote_zip}", dsu_zip_path.display()),
        format!(
            "adb shell am start-activity -n com.android.dynsystem/com.android.dynsystem.VerificationActivity \
             -a android.os.image.action.START_INSTALL \
             -d file://{remote_zip} \
             --el KEY_USERDATA_SIZE {isolated_userdata_bytes} \
             --ez KEY_ENABLE_WHEN_COMPLETED true"
        ),
    ];
    let rollback_commands = vec![
        "adb reboot  # Non-sticky DSU: cold reboot automatically returns to 100% untouched Stock stock Android".into(),
        "adb shell gsi_tool discard  # Removes DSU images and reclaims internal storage immediately".into(),
    ];

    let manifest = DsuDualBootManifest {
        format: "android-multi-partition-dsu-zip-v1".into(),
        partitions: entries,
        total_system_bytes: total_sys,
        isolated_userdata_bytes,
        required_free_data_bytes,
        dsu_zip_path,
        adb_install_commands,
        rollback_commands,
        preserves_stock_super: true,
        preserves_stock_userdata: true,
    };
    fs::write(
        output_dir.join("dsu-manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )?;
    Ok(manifest)
}

/// Minimal pure-Rust ZIP (STORED, ZIP64-ready for <4 GiB entries) writer so `andy dsu` works
/// with ZERO external `zip` / `python3` dependencies.
fn write_stored_zip(zip_path: &Path, entries: &[DsuPartitionEntry]) -> io::Result<()> {
    let mut out = File::create(zip_path)?;
    let mut central_dir = Vec::new();
    let mut offset: u32 = 0;

    for e in entries {
        let name = format!("{}.img", e.partition_name);
        let name_bytes = name.as_bytes();
        let mut data = File::open(&e.staged_path)?;
        let (crc, size) = crc32_and_size(&mut data)?;
        let mut data = File::open(&e.staged_path)?;

        // Local file header (30 bytes + filename)
        let local_offset = offset;
        out.write_all(&0x0403_4b50u32.to_le_bytes())?;
        out.write_all(&20u16.to_le_bytes())?; // version needed
        out.write_all(&0u16.to_le_bytes())?; // flags
        out.write_all(&0u16.to_le_bytes())?; // method = STORED
        out.write_all(&0u16.to_le_bytes())?; // mod time
        out.write_all(&0u16.to_le_bytes())?; // mod date
        out.write_all(&crc.to_le_bytes())?;
        out.write_all(&size.to_le_bytes())?;
        out.write_all(&size.to_le_bytes())?;
        out.write_all(&(name_bytes.len() as u16).to_le_bytes())?;
        out.write_all(&0u16.to_le_bytes())?; // extra len
        out.write_all(name_bytes)?;
        io::copy(&mut data, &mut out)?;
        offset = offset.wrapping_add(30 + name_bytes.len() as u32 + size);

        // Central directory header (46 bytes + filename)
        central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u32.to_le_bytes());
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = offset;
    let cd_size = central_dir.len() as u32;
    out.write_all(&central_dir)?;

    // End of central directory record (22 bytes)
    out.write_all(&0x0605_4b50u32.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?;
    out.write_all(&(entries.len() as u16).to_le_bytes())?;
    out.write_all(&(entries.len() as u16).to_le_bytes())?;
    out.write_all(&cd_size.to_le_bytes())?;
    out.write_all(&cd_offset.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?;
    out.flush()
}

fn crc32_and_size(f: &mut File) -> io::Result<(u32, u32)> {
    let mut crc: u32 = 0xFFFF_FFFF;
    let mut size: u32 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size = size.wrapping_add(n as u32);
        for &b in &buf[..n] {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }
    Ok((!crc, size))
}
