use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use partwin_core::partition::gpt::{self, GptEntry};
use partwin_core::partition::mbr::{MbrEntry, MbrRaw};
use partwin_core::partition::table::{MbrModel, TableModel};
use partwin_core::{
    BlockDevice, CreatePartitionOptions, DiskEngine, ImageDevice, PartitionMetadataUpdate,
    WriteSession,
};

const SECTOR: u32 = 512;
const MIB: u64 = 1024 * 1024;
const IMAGE_SIZE: u64 = 64 * MIB;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TestPaths {
    image: PathBuf,
    journal: PathBuf,
}

fn test_paths(name: &str) -> TestPaths {
    let dir = std::env::temp_dir().join("partwin-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let unique = format!(
        "{name}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    TestPaths {
        image: dir.join(format!("{unique}.img")),
        journal: dir.join(format!("{unique}.journal")),
    }
}

fn new_image(paths: &TestPaths, size_bytes: u64) -> ImageDevice {
    let _ = std::fs::remove_file(&paths.image);
    ImageDevice::create(&paths.image, size_bytes, SECTOR).unwrap()
}

fn cleanup(paths: &TestPaths) {
    let _ = std::fs::remove_file(&paths.image);
    let _ = std::fs::remove_file(&paths.journal);
    let _ = std::fs::remove_file(paths.journal.with_extension("move"));
    let _ = std::fs::remove_file(paths.journal.with_extension("movechunk"));
    let _ = std::fs::remove_file(paths.journal.with_extension("move.tmp"));
    let _ = std::fs::remove_file(paths.journal.with_extension("movechunk.tmp"));
}

fn format_gpt(dev: &mut ImageDevice, paths: &TestPaths) {
    let ss = dev.sector_size();
    let total_sectors = dev.size_bytes() / ss as u64;
    let table = TableModel::format_gpt(dev.size_bytes(), ss).unwrap();
    let mut session = WriteSession::begin(dev, Some(paths.journal.clone())).unwrap();
    table.validate(total_sectors, ss).unwrap();
    table.write(&mut session, total_sectors, ss).unwrap();
    session.commit().unwrap();
}

fn format_mbr(dev: &mut ImageDevice, paths: &TestPaths) {
    let ss = dev.sector_size();
    let total_sectors = dev.size_bytes() / ss as u64;
    let table = TableModel::format_mbr();
    let mut session = WriteSession::begin(dev, Some(paths.journal.clone())).unwrap();
    table.validate(total_sectors, ss).unwrap();
    table.write(&mut session, total_sectors, ss).unwrap();
    session.commit().unwrap();
}

fn backup_gpt_entries(dev: &mut ImageDevice) -> Vec<(usize, GptEntry)> {
    let ss = dev.sector_size();
    let total_sectors = dev.size_bytes() / ss as u64;
    let mut header_sector = vec![0u8; ss as usize];
    dev.read_at((total_sectors - 1) * ss as u64, &mut header_sector)
        .unwrap();
    let header = gpt::parse_header(&header_sector).unwrap();
    assert_eq!(header.current_lba, total_sectors - 1);
    assert_eq!(header.backup_lba, 1);

    let array_len = gpt::entry_array_len(&header).unwrap();
    let mut array = vec![0u8; array_len];
    dev.read_at(header.partition_entry_lba * ss as u64, &mut array)
        .unwrap();
    gpt::parse_raw_entries(&header, &array).unwrap()
}

fn pattern_sector(lba: u64, out: &mut [u8]) {
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = ((lba as u32).wrapping_mul(31)
            ^ (i as u32).wrapping_mul(17)
            ^ 0x5A) as u8;
    }
    out[..8].copy_from_slice(&lba.to_le_bytes());
}

fn write_pattern(dev: &mut ImageDevice, start_lba: u64, sectors: u64) {
    let ss = dev.sector_size() as usize;
    let chunk_sectors = 256u64;
    let mut buffer = vec![0u8; chunk_sectors as usize * ss];
    let mut done = 0u64;
    while done < sectors {
        let count = (sectors - done).min(chunk_sectors);
        for i in 0..count {
            let lba = start_lba + done + i;
            pattern_sector(
                lba,
                &mut buffer[i as usize * ss..(i as usize + 1) * ss],
            );
        }
        dev.write_at((start_lba + done) * ss as u64, &buffer[..count as usize * ss])
            .unwrap();
        done += count;
    }
    dev.flush().unwrap();
}

fn assert_pattern(dev: &mut ImageDevice, start_lba: u64, origin_lba: u64, sectors: u64) {
    let ss = dev.sector_size() as usize;
    let chunk_sectors = 256u64;
    let mut buffer = vec![0u8; chunk_sectors as usize * ss];
    let mut expected = vec![0u8; ss];
    let mut done = 0u64;
    while done < sectors {
        let count = (sectors - done).min(chunk_sectors);
        dev.read_at((start_lba + done) * ss as u64, &mut buffer[..count as usize * ss])
            .unwrap();
        for i in 0..count {
            let lba = start_lba + done + i;
            pattern_sector(origin_lba + done + i, &mut expected);
            assert_eq!(
                &buffer[i as usize * ss..(i as usize + 1) * ss],
                &expected[..],
                "mismatch at sector {lba}"
            );
        }
        done += count;
    }
}

#[test]
fn gpt_create_delete_and_rollback() {
    let paths = test_paths("gpt-basic");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    assert!(backup_gpt_entries(&mut dev).is_empty());

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let first = engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Datos"))
            .unwrap();
        assert_eq!(first, 1);
        let second = engine
            .create_partition(&CreatePartitionOptions::new(8 * MIB).with_name("Fotos"))
            .unwrap();
        assert_eq!(second, 2);
        engine.commit().unwrap();
    }
    assert!(!paths.journal.exists());

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let partitions = engine.table.partitions(SECTOR);
        assert_eq!(partitions.len(), 2);
        assert_eq!(partitions[0].name.as_deref(), Some("Datos"));
        assert_eq!(partitions[0].offset_bytes, MIB);
        assert_eq!(partitions[0].size_bytes, 4 * MIB);
        assert_eq!(partitions[1].name.as_deref(), Some("Fotos"));
        assert_eq!(partitions[1].offset_bytes, 5 * MIB);
        assert_eq!(partitions[1].size_bytes, 8 * MIB);

        // Deleting partition 1 leaves partition 2 intact.
        engine.delete_partition(1).unwrap();
        engine.commit().unwrap();
    }

    let backup = backup_gpt_entries(&mut dev);
    assert_eq!(backup.len(), 1);
    assert_eq!(backup[0].0, 1);
    assert_eq!(backup[0].1.name, "Fotos");

    // Rollback restores a deleted partition.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        assert_eq!(engine.table.partitions(SECTOR).len(), 1);
        engine.delete_partition(2).unwrap();
        assert_eq!(engine.table.partitions(SECTOR).len(), 0);
        engine.rollback().unwrap();
    }
    {
        let engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let partitions = engine.table.partitions(SECTOR);
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].number, 2);
        assert_eq!(partitions[0].name.as_deref(), Some("Fotos"));
        engine.rollback().unwrap();
    }

    drop(dev);
    cleanup(&paths);
}

#[test]
fn gpt_move_partition_overlapping_and_verify_backup() {
    let paths = test_paths("gpt-move");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);

    let partition_lbas = 4 * 1024 * 1024 / SECTOR as u64; // 4 MiB in 512-byte sectors
    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let number = engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Mover"))
            .unwrap();
        assert_eq!(number, 1);
        let entry = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].clone().unwrap(),
            _ => panic!("expected GPT"),
        };
        initial_lba = entry.first_lba;
        assert_eq!(entry.first_lba, 2048);
        engine.commit().unwrap();
    }

    write_pattern(&mut dev, initial_lba, partition_lbas);

    // Move right by 1 MiB: destination overlaps 3 MiB of the source.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(1, MIB as i64).unwrap();
        engine.commit().unwrap();
    }
    let after_right = initial_lba + 2048;
    assert_pattern(&mut dev, after_right, initial_lba, partition_lbas);
    let entry = &backup_gpt_entries(&mut dev)[0].1;
    assert_eq!(entry.first_lba, after_right);
    assert_eq!(entry.last_lba, after_right + partition_lbas - 1);
    assert_eq!(entry.name, "Mover");

    // Move left by 1 MiB: destination overlaps 3 MiB of the source.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(1, -(MIB as i64)).unwrap();
        engine.commit().unwrap();
    }
    let after_left = initial_lba;
    assert_pattern(&mut dev, after_left, initial_lba, partition_lbas);
    let entry = &backup_gpt_entries(&mut dev)[0].1;
    assert_eq!(entry.first_lba, after_left);
    assert_eq!(entry.last_lba, after_left + partition_lbas - 1);
    assert_eq!(entry.name, "Mover");

    drop(dev);
    cleanup(&paths);
}

#[test]
fn gpt_resize_and_overlap_rejections() {
    let paths = test_paths("gpt-resize");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        assert_eq!(
            engine
                .create_partition(&CreatePartitionOptions::new(4 * MIB))
                .unwrap(),
            1
        );
        assert_eq!(
            engine
                .create_partition(&CreatePartitionOptions::new(4 * MIB))
                .unwrap(),
            2
        );

        // Growing partition 1 into partition 2 must fail.
        assert!(engine.resize_partition(1, 8 * MIB).is_err());

        // Shrinking frees 2 MiB, then growing back succeeds.
        engine.resize_partition(1, 2 * MIB).unwrap();
        engine.resize_partition(1, 4 * MIB).unwrap();

        // Moving partition 1 toward partition 2 must fail.
        assert!(engine.move_partition(1, MIB as i64).is_err());
        // Moving beyond the start of the usable area must fail.
        assert!(engine.move_partition(1, -(2 * MIB as i64)).is_err());

        // Resizing to an unaligned size must fail.
        assert!(engine.resize_partition(1, MIB + 1).is_err());

        engine.commit().unwrap();
    }

    {
        let engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let partitions = engine.table.partitions(SECTOR);
        assert_eq!(partitions[0].size_bytes, 4 * MIB);
        assert_eq!(partitions[1].offset_bytes, 5 * MIB);
        engine.rollback().unwrap();
    }

    drop(dev);
    cleanup(&paths);
}

#[test]
fn mbr_create_move_resize_delete() {
    let paths = test_paths("mbr-ops");
    let mut dev = new_image(&paths, 32 * MIB);
    format_mbr(&mut dev, &paths);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        assert_eq!(
            engine
                .create_partition(&CreatePartitionOptions::new(4 * MIB))
                .unwrap(),
            1
        );
        assert_eq!(
            engine
                .create_partition(&CreatePartitionOptions::new(4 * MIB).with_mbr_type(0x83))
                .unwrap(),
            2
        );
        engine.commit().unwrap();
    }

    // Write data to the second partition and move it right by 1 MiB (overlap).
    let second_lba = 5 * 1024 * 1024 / SECTOR as u64;
    let second_lbas = 4 * 1024 * 1024 / SECTOR as u64;
    write_pattern(&mut dev, second_lba, second_lbas);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(2, MIB as i64).unwrap();
        engine.commit().unwrap();
    }
    let moved_lba = second_lba + 2048;
    assert_pattern(&mut dev, moved_lba, second_lba, second_lbas);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let partitions = engine.table.partitions(SECTOR);
        assert_eq!(partitions[1].offset_bytes, moved_lba * SECTOR as u64);
        assert_eq!(partitions[1].size_bytes, 4 * MIB);
        assert_eq!(partitions[1].type_id, "0x83");

        // Grow partition 2 to 8 MiB, then shrink it to 2 MiB.
        engine.resize_partition(2, 8 * MIB).unwrap();
        assert_eq!(engine.table.partitions(SECTOR)[1].size_bytes, 8 * MIB);
        engine.resize_partition(2, 2 * MIB).unwrap();
        assert_eq!(engine.table.partitions(SECTOR)[1].size_bytes, 2 * MIB);

        // Delete partition 1 and recreate it: slot 1 is reused.
        engine.delete_partition(1).unwrap();
        assert_eq!(
            engine
                .create_partition(&CreatePartitionOptions::new(2 * MIB))
                .unwrap(),
            1
        );
        engine.commit().unwrap();
    }

    // Verify the on-disk MBR directly.
    let mut sector = vec![0u8; SECTOR as usize];
    dev.read_at(0, &mut sector).unwrap();
    let raw = partwin_core::partition::mbr::parse_raw(&sector).unwrap();
    assert_eq!(raw.entries[0].unwrap().partition_type, 0x07);
    assert_eq!(raw.entries[0].unwrap().start_lba, 2048);
    assert_eq!(raw.entries[0].unwrap().sector_count, 4096);
    assert_eq!(raw.entries[1].unwrap().partition_type, 0x83);
    assert_eq!(raw.entries[1].unwrap().start_lba, moved_lba as u32);
    assert_eq!(raw.entries[1].unwrap().sector_count, 4096);

    drop(dev);
    cleanup(&paths);
}

#[test]
fn gpt_move_updates_ntfs_hidden_sectors_in_primary_and_backup() {
    let paths = test_paths("gpt-move-ntfs");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);

    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let number = engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("NTFS"))
            .unwrap();
        assert_eq!(number, 1);
        initial_lba = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].as_ref().unwrap().first_lba,
            _ => panic!("expected GPT"),
        };
        engine.commit().unwrap();
    }

    let boot = ntfs_boot_sector(initial_lba as u32);
    dev.write_at(initial_lba * SECTOR as u64, &boot).unwrap();
    let backup_offset = (initial_lba + (4 * MIB / SECTOR as u64) - 1) * SECTOR as u64;
    dev.write_at(backup_offset, &boot).unwrap();
    dev.flush().unwrap();

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(1, MIB as i64).unwrap();
        engine.commit().unwrap();
    }

    let new_lba = initial_lba + MIB / SECTOR as u64;
    let mut primary = vec![0u8; SECTOR as usize];
    let mut backup = vec![0u8; SECTOR as usize];
    dev.read_at(new_lba * SECTOR as u64, &mut primary).unwrap();
    dev.read_at(backup_offset + MIB, &mut backup).unwrap();
    for sector in [&primary, &backup] {
        let parsed = partwin_core::fs::ntfs::parse_boot_sector(sector).unwrap();
        assert_eq!(parsed.hidden_sectors, new_lba as u32);
        assert_eq!(parsed.volume_serial, 0x1122_3344_5566_7788);
        assert_eq!(parsed.total_sectors, 8000);
    }

    drop(dev);
    cleanup(&paths);
}

fn fat32_boot_sector(hidden_sectors: u32) -> Vec<u8> {
    let mut sector = vec![0u8; 512];
    sector[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    sector[3..11].copy_from_slice(b"MSWIN4.1");
    sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
    sector[0x0D] = 8;
    sector[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
    sector[0x10] = 2;
    sector[0x15] = 0xF8;
    sector[0x1C..0x20].copy_from_slice(&hidden_sectors.to_le_bytes());
    sector[0x20..0x24].copy_from_slice(&1_000_000u32.to_le_bytes());
    sector[0x24..0x28].copy_from_slice(&1000u32.to_le_bytes());
    sector[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
    sector[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
    sector[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
    sector[0x43..0x47].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    sector[0x52..0x5A].copy_from_slice(b"FAT32   ");
    sector[510..512].copy_from_slice(&[0x55, 0xAA]);
    sector
}

fn exfat_boot_region(partition_offset: u64) -> Vec<u8> {
    let bps = 512usize;
    let mut boot = vec![0u8; bps];
    boot[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
    boot[3..11].copy_from_slice(b"EXFAT   ");
    boot[0x40..0x48].copy_from_slice(&partition_offset.to_le_bytes());
    let volume_length = 2048u64 + 100_000u64 * 8;
    boot[0x48..0x50].copy_from_slice(&volume_length.to_le_bytes());
    boot[0x50..0x54].copy_from_slice(&24u32.to_le_bytes());
    boot[0x54..0x58].copy_from_slice(&1024u32.to_le_bytes());
    boot[0x58..0x5C].copy_from_slice(&2048u32.to_le_bytes());
    boot[0x5C..0x60].copy_from_slice(&100_000u32.to_le_bytes());
    boot[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
    boot[0x64..0x68].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    boot[0x6C] = 9;
    boot[0x6D] = 3;
    boot[0x6E] = 1;
    boot[510..512].copy_from_slice(&[0x55, 0xAA]);

    let mut region = vec![0u8; 24 * bps];
    region[..bps].copy_from_slice(&boot);
    partwin_core::fs::exfat::write_boot_region_checksum(&mut region[..12 * bps], bps).unwrap();
    let primary = region[..12 * bps].to_vec();
    region[12 * bps..].copy_from_slice(&primary);
    region
}

#[test]
fn gpt_move_updates_fat32_hidden_sectors_in_primary_and_backup() {
    let paths = test_paths("gpt-move-fat32");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);

    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("FAT32"))
            .unwrap();
        initial_lba = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].as_ref().unwrap().first_lba,
            _ => panic!("expected GPT"),
        };
        engine.commit().unwrap();
    }

    let boot = fat32_boot_sector(initial_lba as u32);
    dev.write_at(initial_lba * SECTOR as u64, &boot).unwrap();
    // FAT32 backup boot sector at relative sector 6.
    dev.write_at((initial_lba + 6) * SECTOR as u64, &boot)
        .unwrap();
    dev.flush().unwrap();

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(1, MIB as i64).unwrap();
        engine.commit().unwrap();
    }

    let new_lba = initial_lba + MIB / SECTOR as u64;
    for relative_sector in [0u64, 6] {
        let mut sector = vec![0u8; SECTOR as usize];
        dev.read_at((new_lba + relative_sector) * SECTOR as u64, &mut sector)
            .unwrap();
        let parsed = partwin_core::fs::fat::parse_boot_sector(&sector).unwrap();
        assert_eq!(parsed.hidden_sectors, new_lba as u32);
        assert_eq!(parsed.total_sectors(), 1_000_000);
        assert_eq!(parsed.volume_id, 0x1234_5678);
    }

    drop(dev);
    cleanup(&paths);
}

#[test]
fn gpt_move_updates_exfat_partition_offset_and_checksums() {
    let paths = test_paths("gpt-move-exfat");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);

    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("exFAT"))
            .unwrap();
        initial_lba = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].as_ref().unwrap().first_lba,
            _ => panic!("expected GPT"),
        };
        engine.commit().unwrap();
    }

    let region = exfat_boot_region(initial_lba);
    dev.write_at(initial_lba * SECTOR as u64, &region).unwrap();
    dev.flush().unwrap();

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(1, MIB as i64).unwrap();
        engine.commit().unwrap();
    }

    let new_lba = initial_lba + MIB / SECTOR as u64;
    let mut moved_region = vec![0u8; 24 * 512];
    dev.read_at(new_lba * SECTOR as u64, &mut moved_region)
        .unwrap();
    let primary = &moved_region[..12 * 512];
    let backup = &moved_region[12 * 512..];
    partwin_core::fs::exfat::verify_boot_region_checksum(primary, 512).unwrap();
    partwin_core::fs::exfat::verify_boot_region_checksum(backup, 512).unwrap();
    let primary_boot = partwin_core::fs::exfat::parse_boot_sector(&primary[..512]).unwrap();
    let backup_boot = partwin_core::fs::exfat::parse_boot_sector(&backup[..512]).unwrap();
    assert_eq!(primary_boot.partition_offset, new_lba);
    assert_eq!(backup_boot.partition_offset, new_lba);
    assert_eq!(primary_boot.volume_serial, 0x1122_3344);
    assert!(partwin_core::fs::exfat::same_volume(
        &primary_boot,
        &backup_boot
    ));

    drop(dev);
    cleanup(&paths);
}

fn ntfs_boot_sector(hidden_sectors: u32) -> Vec<u8> {
    let mut sector = vec![0u8; 512];
    sector[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    sector[3..11].copy_from_slice(b"NTFS    ");
    sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
    sector[0x0D] = 8;
    sector[0x15] = 0xF8;
    sector[0x1C..0x20].copy_from_slice(&hidden_sectors.to_le_bytes());
    sector[0x28..0x30].copy_from_slice(&8000u64.to_le_bytes());
    sector[0x30..0x38].copy_from_slice(&100u64.to_le_bytes());
    sector[0x38..0x40].copy_from_slice(&2u64.to_le_bytes());
    sector[0x40] = 0xF6;
    sector[0x44] = 1;
    sector[0x48..0x50].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    sector[510..512].copy_from_slice(&[0x55, 0xAA]);
    sector
}

#[test]
fn rejects_no_space_and_reserved_mbr_disks() {
    let paths = test_paths("errors");
    let mut dev = new_image(&paths, 8 * MIB);
    format_gpt(&mut dev, &paths);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        // The usable area cannot fit a 64 MiB partition.
        assert!(
            engine
                .create_partition(&CreatePartitionOptions::new(64 * MIB))
                .is_err()
        );
        // A non-sector-aligned size must be rejected.
        assert!(
            engine
                .create_partition(&CreatePartitionOptions::new(MIB + 1))
                .is_err()
        );
        engine.commit().unwrap();
    }

    drop(dev);
    cleanup(&paths);

    // An existing extended MBR container is parsed and primary creation avoids it.
    let paths = test_paths("mbr-extended");
    let mut dev = new_image(&paths, 32 * MIB);
    let mut raw = partwin_core::partition::mbr::MbrRaw {
        boot_code: [0u8; 440],
        disk_signature: 0x11223344,
        entries: [None; 4],
    };
    raw.entries[0] = Some(partwin_core::partition::mbr::MbrEntry::new_lba(
        0x0F, 2048, 4096,
    ));
    let sector = partwin_core::partition::mbr::serialize(&raw, SECTOR as usize);
    dev.write_at(0, &sector).unwrap();
    dev.flush().unwrap();

    let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
    let number = engine
        .create_partition(&CreatePartitionOptions::new(MIB))
        .unwrap();
    assert_eq!(number, 2);
    let partitions = engine.table.partitions(SECTOR);
    assert_eq!(partitions.len(), 2);
    assert_eq!(partitions[0].number, 1);
    assert_eq!(partitions[1].number, 2);
    assert_eq!(partitions[1].offset_bytes, 3 * MIB);
    engine.commit().unwrap();

    drop(dev);
    cleanup(&paths);
}

struct FailingDevice<'a> {
    inner: &'a mut ImageDevice,
    writes_left: usize,
}

impl partwin_core::BlockDevice for FailingDevice<'_> {
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> partwin_core::Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> partwin_core::Result<()> {
        if self.writes_left == 0 {
            return Err(partwin_core::Error::Operation(
                "injected write failure".into(),
            ));
        }
        self.writes_left -= 1;
        self.inner.write_at(offset, buf)
    }

    fn flush(&mut self) -> partwin_core::Result<()> {
        self.inner.flush()
    }
}

#[test]
fn move_resumes_after_mid_copy_failure() {
    let paths = test_paths("move-crash-mid");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Crash"))
            .unwrap();
        initial_lba = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].as_ref().unwrap().first_lba,
            _ => panic!("expected GPT"),
        };
        engine.commit().unwrap();
    }
    let partition_lbas = 4 * 1024 * 1024 / SECTOR as u64;
    write_pattern(&mut dev, initial_lba, partition_lbas);

    {
        let mut failing = FailingDevice {
            inner: &mut dev,
            writes_left: 1,
        };
        let mut engine = DiskEngine::open(&mut failing, Some(paths.journal.clone())).unwrap();
        let err = engine.move_partition(1, MIB as i64).unwrap_err();
        assert!(err.to_string().contains("injected write failure"));
        // Engine dropped without commit: table journal is rolled back, move plan remains.
    }

    let (move_path, staging_path) = partwin_core::move_plan::move_paths(&paths.journal);
    assert!(move_path.exists(), "move plan must remain after failure");
    assert!(staging_path.exists(), "staged chunk must remain after failure");

    assert_eq!(partwin_core::recover_journal(&mut dev, &paths.journal).unwrap(), 0);
    assert!(partwin_core::recover_move_plan(&mut dev, &paths.journal).unwrap());
    assert!(!move_path.exists());
    assert!(!staging_path.exists());

    let new_lba = initial_lba + MIB / SECTOR as u64;
    {
        let engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let entry = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].clone().unwrap(),
            _ => panic!("expected GPT"),
        };
        assert_eq!(entry.first_lba, new_lba);
        assert_eq!(entry.last_lba, new_lba + partition_lbas - 1);
        engine.rollback().unwrap();
    }
    assert_pattern(&mut dev, new_lba, initial_lba, partition_lbas);

    drop(dev);
    cleanup(&paths);
}

#[test]
fn move_recovery_after_crash_before_commit() {
    let paths = test_paths("move-crash-before-commit");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Crash2"))
            .unwrap();
        initial_lba = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].as_ref().unwrap().first_lba,
            _ => panic!("expected GPT"),
        };
        engine.commit().unwrap();
    }
    let partition_lbas = 4 * 1024 * 1024 / SECTOR as u64;
    write_pattern(&mut dev, initial_lba, partition_lbas);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(1, MIB as i64).unwrap();
        // Simulate a crash before engine.commit().
    }

    let (move_path, staging_path) = partwin_core::move_plan::move_paths(&paths.journal);
    assert!(move_path.exists());
    assert!(!staging_path.exists());
    assert_eq!(partwin_core::recover_journal(&mut dev, &paths.journal).unwrap(), 0);
    assert!(partwin_core::recover_move_plan(&mut dev, &paths.journal).unwrap());
    assert!(!move_path.exists());

    let new_lba = initial_lba + MIB / SECTOR as u64;
    {
        let engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let entry = match &engine.table {
            TableModel::Gpt(model) => model.entries[0].clone().unwrap(),
            _ => panic!("expected GPT"),
        };
        assert_eq!(entry.first_lba, new_lba);
        engine.rollback().unwrap();
    }
    assert_pattern(&mut dev, new_lba, initial_lba, partition_lbas);

    drop(dev);
    cleanup(&paths);
}

#[test]
fn mbr_gpt_roundtrip_preserves_partition_data_and_boot_flags() {
    const BASIC_DATA_GUID: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
    const LINUX_FILESYSTEM_GUID: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

    let paths = test_paths("convert-roundtrip");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_mbr(&mut dev, &paths);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let first = engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_mbr_type(0x07))
            .unwrap();
        let second = engine
            .create_partition(&CreatePartitionOptions::new(8 * MIB).with_mbr_type(0x83))
            .unwrap();
        assert_eq!((first, second), (1, 2));
        engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    active: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        engine.commit().unwrap();
    }

    let initial = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(initial.len(), 2);
    let first_lba = initial[0].offset_bytes / SECTOR as u64;
    let first_sectors = initial[0].size_bytes / SECTOR as u64;
    let second_lba = initial[1].offset_bytes / SECTOR as u64;
    let second_sectors = initial[1].size_bytes / SECTOR as u64;
    write_pattern(&mut dev, first_lba, first_sectors);
    write_pattern(&mut dev, second_lba, second_sectors);

    // MBR -> GPT keeps extents, maps types, translates the active flag into the
    // GPT legacy-BIOS-bootable attribute and generates a valid backup GPT.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let outcome = engine.convert_partition_table("gpt").unwrap();
        assert_eq!(outcome.from, "mbr");
        assert_eq!(outcome.to, "gpt");
        assert_eq!(outcome.partitions, 2);
        engine.commit().unwrap();
    }

    let gpt_table = TableModel::read_from(&mut dev).unwrap();
    let gpt_partitions = gpt_table.partitions(SECTOR);
    assert_eq!(gpt_partitions.len(), 2);
    assert_eq!(gpt_partitions[0].offset_bytes, initial[0].offset_bytes);
    assert_eq!(gpt_partitions[0].size_bytes, initial[0].size_bytes);
    assert_eq!(gpt_partitions[0].type_id, BASIC_DATA_GUID);
    assert_eq!(gpt_partitions[0].attributes, Some(4));
    assert!(gpt_partitions[0].unique_id.is_some());
    assert_eq!(gpt_partitions[1].offset_bytes, initial[1].offset_bytes);
    assert_eq!(gpt_partitions[1].size_bytes, initial[1].size_bytes);
    assert_eq!(gpt_partitions[1].type_id, LINUX_FILESYSTEM_GUID);
    assert_eq!(gpt_partitions[1].attributes, Some(0));
    assert_eq!(backup_gpt_entries(&mut dev).len(), 2);
    assert_pattern(&mut dev, first_lba, first_lba, first_sectors);
    assert_pattern(&mut dev, second_lba, second_lba, second_sectors);

    // GPT -> MBR restores the active flag and clears stale GPT metadata.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let outcome = engine.convert_partition_table("mbr").unwrap();
        assert_eq!(outcome.from, "gpt");
        assert_eq!(outcome.to, "mbr");
        engine.commit().unwrap();
    }

    let mbr_table = TableModel::read_from(&mut dev).unwrap();
    let mbr_partitions = mbr_table.partitions(SECTOR);
    assert_eq!(mbr_partitions.len(), 2);
    assert_eq!(mbr_partitions[0].type_id, "0x07");
    assert_eq!(mbr_partitions[0].active, Some(true));
    assert_eq!(mbr_partitions[0].offset_bytes, initial[0].offset_bytes);
    assert_eq!(mbr_partitions[0].size_bytes, initial[0].size_bytes);
    assert_eq!(mbr_partitions[1].type_id, "0x83");
    assert_eq!(mbr_partitions[1].active, Some(false));
    assert_eq!(mbr_partitions[1].offset_bytes, initial[1].offset_bytes);
    assert_eq!(mbr_partitions[1].size_bytes, initial[1].size_bytes);

    let ss = SECTOR as usize;
    let mut sector1 = vec![0u8; ss];
    dev.read_at(SECTOR as u64, &mut sector1).unwrap();
    assert_ne!(&sector1[..8], gpt::GPT_SIGNATURE);
    assert!(sector1.iter().all(|&b| b == 0));
    let mut primary_entries = vec![0u8; ss];
    dev.read_at(2 * SECTOR as u64, &mut primary_entries).unwrap();
    assert!(primary_entries.iter().all(|&b| b == 0));
    let total_sectors = IMAGE_SIZE / SECTOR as u64;
    let mut last_sector = vec![0u8; ss];
    dev.read_at((total_sectors - 1) * SECTOR as u64, &mut last_sector)
        .unwrap();
    assert!(last_sector.iter().all(|&b| b == 0));
    assert_pattern(&mut dev, first_lba, first_lba, first_sectors);
    assert_pattern(&mut dev, second_lba, second_lba, second_sectors);

    drop(dev);
    cleanup(&paths);
}

#[test]
fn gpt_to_mbr_marks_efi_partition_active() {
    let paths = test_paths("convert-efi-active");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let options = CreatePartitionOptions::new(4 * MIB).with_gpt_type_guid(
            gpt::parse_guid("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").unwrap(),
        );
        engine.create_partition(&options).unwrap();
        engine.commit().unwrap();
    }
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.convert_partition_table("mbr").unwrap();
        engine.commit().unwrap();
    }
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].type_id, "0xEF");
    assert_eq!(partitions[0].active, Some(true));
    drop(dev);
    cleanup(&paths);
}

#[test]
fn conversion_rollback_restores_original_table() {
    let paths = test_paths("convert-rollback");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Keep"))
            .unwrap();
        engine.commit().unwrap();
    }
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.convert_partition_table("mbr").unwrap();
        assert!(matches!(engine.table, TableModel::Mbr(_)));
        engine.rollback().unwrap();
    }
    let table = TableModel::read_from(&mut dev).unwrap();
    match table {
        TableModel::Gpt(model) => {
            let partitions = model.entries.iter().flatten().collect::<Vec<_>>();
            assert_eq!(partitions.len(), 1);
            assert_eq!(partitions[0].name, "Keep");
        }
        _ => panic!("rollback did not restore GPT"),
    }
    assert_eq!(backup_gpt_entries(&mut dev).len(), 1);
    drop(dev);
    cleanup(&paths);
}

#[test]
fn conversion_rejects_unsupported_and_dangerous_cases() {
    // GPT with more than four partitions cannot become MBR.
    let paths = test_paths("convert-too-many");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        for index in 0..5 {
            engine
                .create_partition(
                    &CreatePartitionOptions::new(MIB).with_name(format!("P{index}")),
                )
                .unwrap();
        }
        engine.commit().unwrap();
    }
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let err = engine.convert_partition_table("mbr").unwrap_err();
        assert!(
            err.to_string().contains("4 particiones"),
            "unexpected error: {err}"
        );
        engine.rollback().unwrap();
    }
    assert!(matches!(
        TableModel::read_from(&mut dev).unwrap(),
        TableModel::Gpt(_)
    ));
    drop(dev);
    cleanup(&paths);

    // MBR with an extended partition cannot become GPT.
    let paths = test_paths("convert-extended");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    let table = TableModel::Mbr(Box::new(MbrModel {
        raw: MbrRaw {
            boot_code: [0u8; 440],
            disk_signature: 0x1234_5678,
            entries: [Some(MbrEntry::new_lba(0x05, 2048, 4096)), None, None, None],
        },
        logicals: Vec::new(),
        extended_slot: Some(0),
    }));
    {
        let mut session = WriteSession::begin(&mut dev, Some(paths.journal.clone())).unwrap();
        table
            .write(&mut session, IMAGE_SIZE / SECTOR as u64, SECTOR)
            .unwrap();
        session.commit().unwrap();
    }
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let err = engine.convert_partition_table("gpt").unwrap_err();
        assert!(
            err.to_string().contains("extendida"),
            "unexpected error: {err}"
        );
        engine.rollback().unwrap();
    }
    drop(dev);
    cleanup(&paths);

    // MBR partition occupying the tail where GPT stores its backup structures.
    let paths = test_paths("convert-tail-overlap");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_mbr(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(63 * MIB).with_mbr_type(0x07))
            .unwrap();
        engine.commit().unwrap();
    }
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let err = engine.convert_partition_table("gpt").unwrap_err();
        assert!(
            err.to_string().contains("reservadas"),
            "unexpected error: {err}"
        );
        engine.rollback().unwrap();
    }
    drop(dev);
    cleanup(&paths);

    // Corrupt GPT backup header must block conversion.
    let paths = test_paths("convert-backup-corrupt");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Data"))
            .unwrap();
        engine.commit().unwrap();
    }
    let total_sectors = IMAGE_SIZE / SECTOR as u64;
    let backup_offset = (total_sectors - 1) * SECTOR as u64;
    let mut backup = vec![0u8; SECTOR as usize];
    dev.read_at(backup_offset, &mut backup).unwrap();
    backup[0] ^= 0xFF;
    dev.write_at(backup_offset, &backup).unwrap();
    dev.flush().unwrap();
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let err = engine.convert_partition_table("mbr").unwrap_err();
        assert!(
            err.to_string().contains("respaldo"),
            "unexpected error: {err}"
        );
        engine.rollback().unwrap();
    }
    assert!(matches!(
        TableModel::read_from(&mut dev).unwrap(),
        TableModel::Gpt(_)
    ));
    drop(dev);
    cleanup(&paths);

    // Unknown GPT type GUID has no MBR equivalent.
    let paths = test_paths("convert-unknown-type");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let options = CreatePartitionOptions::new(4 * MIB).with_gpt_type_guid(
            gpt::parse_guid("12345678-1234-1234-1234-123456789ABC").unwrap(),
        );
        engine.create_partition(&options).unwrap();
        engine.commit().unwrap();
    }
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let err = engine.convert_partition_table("mbr").unwrap_err();
        assert!(
            err.to_string().contains("sin equivalente MBR"),
            "unexpected error: {err}"
        );
        engine.rollback().unwrap();
    }
    drop(dev);
    cleanup(&paths);
}

#[test]
fn mbr_logical_partitions_lifecycle_and_persistence() {
    let paths = test_paths("mbr-logical");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_mbr(&mut dev, &paths);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let primary = engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_mbr_type(0x07))
            .unwrap();
        assert_eq!(primary, 1);
        let extended = engine
            .create_partition(&CreatePartitionOptions::new(32 * MIB).with_mbr_type(0x0F))
            .unwrap();
        assert_eq!(extended, 2);

        let first_logical = engine
            .create_partition(
                &CreatePartitionOptions::new(4 * MIB)
                    .with_mbr_type(0x83)
                    .with_logical(true),
            )
            .unwrap();
        let second_logical = engine
            .create_partition(
                &CreatePartitionOptions::new(8 * MIB)
                    .with_mbr_type(0x07)
                    .with_logical(true),
            )
            .unwrap();
        assert_eq!((first_logical, second_logical), (5, 6));

        // Creating a second extended container is rejected.
        let err = engine
            .create_partition(&CreatePartitionOptions::new(2 * MIB).with_mbr_type(0x0F))
            .unwrap_err();
        assert!(err.to_string().contains("extendida"), "unexpected error: {err}");
        // A GPT-style logical partition is rejected.
        let err = engine
            .create_partition(&CreatePartitionOptions::new(MIB).with_logical(true).with_mbr_type(0x05))
            .unwrap_err();
        assert!(err.to_string().contains("extendido"), "unexpected error: {err}");
        engine.commit().unwrap();
    }

    let table = TableModel::read_from(&mut dev).unwrap();
    let partitions = table.partitions(SECTOR);
    assert_eq!(partitions.len(), 4);
    assert_eq!(partitions[0].number, 1);
    assert_eq!(partitions[0].offset_bytes, MIB);
    assert_eq!(partitions[0].size_bytes, 4 * MIB);
    assert_eq!(partitions[1].number, 2);
    assert_eq!(partitions[1].type_id, "0x0F");
    assert_eq!(partitions[1].offset_bytes, 5 * MIB);
    assert_eq!(partitions[1].size_bytes, 32 * MIB);
    assert_eq!(partitions[2].number, 5);
    assert_eq!(partitions[2].offset_bytes, 6 * MIB);
    assert_eq!(partitions[2].size_bytes, 4 * MIB);
    assert_eq!(partitions[2].type_id, "0x83");
    assert_eq!(partitions[3].number, 6);
    assert_eq!(partitions[3].offset_bytes, 11 * MIB);
    assert_eq!(partitions[3].size_bytes, 8 * MIB);
    assert_eq!(partitions[3].type_id, "0x07");

    // Verify the on-disk EBR chain pointers and relative offsets.
    let ss = SECTOR as usize;
    let mut first_ebr = vec![0u8; ss];
    dev.read_at(5 * MIB, &mut first_ebr).unwrap();
    let first_ebr = partwin_core::partition::mbr::parse_raw(&first_ebr).unwrap();
    let first_logical = first_ebr.entries[0].unwrap();
    assert_eq!(first_logical.partition_type, 0x83);
    assert_eq!(first_logical.start_lba, 2048);
    assert_eq!(first_logical.sector_count, 8192);
    let link = first_ebr.entries[1].unwrap();
    assert_eq!(link.partition_type, 0x0F);
    assert_eq!(link.start_lba, 10240);
    let mut second_ebr = vec![0u8; ss];
    dev.read_at(10 * MIB, &mut second_ebr).unwrap();
    let second_ebr = partwin_core::partition::mbr::parse_raw(&second_ebr).unwrap();
    let second_logical = second_ebr.entries[0].unwrap();
    assert_eq!(second_logical.partition_type, 0x07);
    assert_eq!(second_logical.start_lba, 2048);
    assert_eq!(second_logical.sector_count, 16384);
    assert!(second_ebr.entries[1].is_none());

    let second_lba = (11 * MIB) / SECTOR as u64;
    let second_sectors = (8 * MIB) / SECTOR as u64;
    write_pattern(&mut dev, second_lba, second_sectors);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        // Logical metadata edit works; active flag is rejected on logicals.
        engine
            .update_partition_metadata(
                5,
                &PartitionMetadataUpdate {
                    mbr_type: Some(0x82),
                    ..Default::default()
                },
            )
            .unwrap();
        let err = engine
            .update_partition_metadata(
                5,
                &PartitionMetadataUpdate {
                    active: Some(true),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("activa"), "unexpected error: {err}");

        // The extended container itself is hidden and cannot be edited/moved.
        let err = engine
            .update_partition_metadata(
                2,
                &PartitionMetadataUpdate {
                    mbr_type: Some(0x07),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("extendida"), "unexpected error: {err}");

        // Resizing logical 5 into EBR 2 / logical 6 is rejected.
        let err = engine.resize_partition(5, 5 * MIB).unwrap_err();
        assert!(err.to_string().contains("EBR"), "unexpected error: {err}");
        // Moving logical 6 onto its own EBR is rejected.
        let err = engine.move_partition(6, -(MIB as i64)).unwrap_err();
        assert!(err.to_string().contains("EBR"), "unexpected error: {err}");
        // Moving logical 6 forward by 1 MiB preserves its data.
        engine.move_partition(6, MIB as i64).unwrap();
        // Growing logical 6 to 10 MiB fits inside the extended container.
        engine.resize_partition(6, 10 * MIB).unwrap();
        engine.commit().unwrap();
    }

    let new_lba = second_lba + MIB / SECTOR as u64;
    assert_pattern(&mut dev, new_lba, second_lba, second_sectors);
    let table = TableModel::read_from(&mut dev).unwrap();
    let partitions = table.partitions(SECTOR);
    assert_eq!(partitions.len(), 4);
    assert_eq!(partitions[0].type_id, "0x07");
    assert_eq!(partitions[1].number, 2);
    assert_eq!(partitions[1].type_id, "0x0F");
    assert_eq!(partitions[2].number, 5);
    assert_eq!(partitions[2].type_id, "0x82");
    assert_eq!(partitions[3].number, 6);
    assert_eq!(partitions[3].offset_bytes, 12 * MIB);
    assert_eq!(partitions[3].size_bytes, 10 * MIB);

    // Deleting the first logical re-points the chain from the extended start.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.delete_partition(5).unwrap();
        engine.commit().unwrap();
    }
    {
        let mut ebr = vec![0u8; ss];
        dev.read_at(5 * MIB, &mut ebr).unwrap();
        let ebr = partwin_core::partition::mbr::parse_raw(&ebr).unwrap();
        let entry = ebr.entries[0].unwrap();
        assert_eq!(entry.partition_type, 0x07);
        assert_eq!(entry.start_lba, 14336);
        assert_eq!(entry.sector_count, 20480);
        assert!(ebr.entries[1].is_none());
    }
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(partitions.len(), 3);
    assert_eq!(partitions[2].number, 5);
    assert_eq!(partitions[2].offset_bytes, 12 * MIB);
    assert_eq!(partitions[2].size_bytes, 10 * MIB);

    // Deleting the last logical clears the EBR, then the container can be deleted.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.delete_partition(5).unwrap();
        engine.commit().unwrap();
    }
    let mut ebr = vec![0u8; ss];
    dev.read_at(5 * MIB, &mut ebr).unwrap();
    assert!(ebr.iter().all(|&b| b == 0));
    assert_eq!(TableModel::read_from(&mut dev).unwrap().partitions(SECTOR).len(), 2);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.delete_partition(2).unwrap();
        engine.commit().unwrap();
    }
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].number, 1);

    drop(dev);
    cleanup(&paths);
}

#[test]
fn mbr_logical_move_recovery_after_crash() {
    let paths = test_paths("mbr-logical-move-crash");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_mbr(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(32 * MIB).with_mbr_type(0x0F))
            .unwrap();
        engine
            .create_partition(
                &CreatePartitionOptions::new(4 * MIB)
                    .with_mbr_type(0x07)
                    .with_logical(true),
            )
            .unwrap();
        engine.commit().unwrap();
    }
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    let logical = partitions
        .iter()
        .find(|partition| partition.number == 5)
        .unwrap()
        .clone();
    let initial_lba = logical.offset_bytes / SECTOR as u64;
    let partition_lbas = (4 * MIB) / SECTOR as u64;
    write_pattern(&mut dev, initial_lba, partition_lbas);

    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine.move_partition(5, MIB as i64).unwrap();
        // Simulate a crash before engine.commit().
    }

    let (move_path, _) = partwin_core::move_plan::move_paths(&paths.journal);
    assert!(move_path.exists());
    assert_eq!(partwin_core::recover_journal(&mut dev, &paths.journal).unwrap(), 0);
    assert!(partwin_core::recover_move_plan(&mut dev, &paths.journal).unwrap());

    let new_lba = initial_lba + MIB / SECTOR as u64;
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    let logical = partitions
        .iter()
        .find(|partition| partition.number == 5)
        .unwrap();
    assert_eq!(logical.offset_bytes, new_lba * SECTOR as u64);
    assert_eq!(logical.size_bytes, 4 * MIB);
    assert_pattern(&mut dev, new_lba, initial_lba, partition_lbas);

    drop(dev);
    cleanup(&paths);
}

#[test]
fn mbr_logical_requires_extended_container() {
    let paths = test_paths("mbr-logical-no-extended");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_mbr(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        let err = engine
            .create_partition(&CreatePartitionOptions::new(MIB).with_logical(true))
            .unwrap_err();
        assert!(err.to_string().contains("extendida"), "unexpected error: {err}");
        engine.rollback().unwrap();
    }
    drop(dev);
    cleanup(&paths);
}

#[test]
fn partition_hide_show_gpt_and_mbr() {
    use partwin_core::partition::table::GPT_ATTRIBUTE_HIDDEN;

    // GPT hidden bit 62 combines with explicit attributes.
    let paths = test_paths("hide-gpt");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_gpt(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Data"))
            .unwrap();
        engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    attributes: Some(0x1),
                    hidden: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            engine.table.partitions(SECTOR)[0].attributes,
            Some(0x1 | GPT_ATTRIBUTE_HIDDEN)
        );
        engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    hidden: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(engine.table.partitions(SECTOR)[0].attributes, Some(0x1));
        engine.commit().unwrap();
    }
    drop(dev);
    cleanup(&paths);

    // MBR toggles between visible and hidden type pairs for primaries and logicals.
    let paths = test_paths("hide-mbr");
    let mut dev = new_image(&paths, IMAGE_SIZE);
    format_mbr(&mut dev, &paths);
    {
        let mut engine = DiskEngine::open(&mut dev, Some(paths.journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_mbr_type(0x07))
            .unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(32 * MIB).with_mbr_type(0x0F))
            .unwrap();
        engine
            .create_partition(
                &CreatePartitionOptions::new(4 * MIB)
                    .with_mbr_type(0x07)
                    .with_logical(true),
            )
            .unwrap();
        engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    hidden: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        engine
            .update_partition_metadata(
                5,
                &PartitionMetadataUpdate {
                    hidden: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        let partitions = engine.table.partitions(SECTOR);
        assert_eq!(
            partitions.iter().find(|p| p.number == 1).unwrap().type_id,
            "0x17"
        );
        assert_eq!(
            partitions.iter().find(|p| p.number == 5).unwrap().type_id,
            "0x17"
        );
        engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    hidden: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        engine
            .update_partition_metadata(
                5,
                &PartitionMetadataUpdate {
                    hidden: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        let partitions = engine.table.partitions(SECTOR);
        assert_eq!(
            partitions.iter().find(|p| p.number == 1).unwrap().type_id,
            "0x07"
        );
        assert_eq!(
            partitions.iter().find(|p| p.number == 5).unwrap().type_id,
            "0x07"
        );

        // Types without a hidden variant are rejected instead of being lost.
        engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    mbr_type: Some(0xEF),
                    ..Default::default()
                },
            )
            .unwrap();
        let err = engine
            .update_partition_metadata(
                1,
                &PartitionMetadataUpdate {
                    hidden: Some(true),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("variante oculta"), "unexpected error: {err}");
        engine.rollback().unwrap();
    }
    drop(dev);
    cleanup(&paths);
}