use std::path::{Path, PathBuf};
use std::time::Duration;

use partwin_core::fs::exfat::ExfatBootSector;
use partwin_core::fs::fat::{FatBootSector, FatFsInfo, FatType};
use partwin_core::fs::{self, FilesystemKind};
use partwin_core::partition::table::TableModel;
use partwin_core::{BlockDevice, PhysicalDiskDevice, service};

const MIB: u64 = 1024 * 1024;

struct PartitionState {
    offset: u64,
    size: u64,
    sector_size: u32,
    boot: Vec<u8>,
}

fn read_state(disk: u32) -> PartitionState {
    let mut device = PhysicalDiskDevice::open_read_only(disk).expect("open disk read-only");
    let sector_size = device.sector_size();
    let table = TableModel::read_from(&mut device).expect("read partition table");
    let partition = table
        .partitions(sector_size)
        .into_iter()
        .next()
        .expect("partition 1");
    let boot = fs::read_partition_boot_sector(&mut device, partition.offset_bytes)
        .expect("read partition boot sector");
    PartitionState {
        offset: partition.offset_bytes,
        size: partition.size_bytes,
        sector_size,
        boot,
    }
}

fn read_raw(disk: u32, offset: u64, len: usize) -> Vec<u8> {
    let mut device = PhysicalDiskDevice::open_read_only(disk).expect("open disk read-only");
    let sector_size = device.sector_size() as u64;
    let aligned_start = offset / sector_size * sector_size;
    let within = (offset - aligned_start) as usize;
    let total = (within + len).div_ceil(sector_size as usize) * sector_size as usize;
    let mut buffer = vec![0u8; total];
    device.read_at(aligned_start, &mut buffer).expect("read raw bytes");
    buffer[within..within + len].to_vec()
}

fn marker_content(marker: &Path) -> Option<String> {
    std::fs::read_to_string(marker)
        .ok()
        .map(|text| text.trim().to_string())
}

fn wait_for_marker(marker: &Path, expected: &str) -> bool {
    for _ in 0..40 {
        if marker_content(marker).as_deref() == Some(expected) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

fn wait_for_marker_anywhere(expected: &str) -> Option<PathBuf> {
    for _ in 0..40 {
        for letter in 'D'..='Z' {
            let marker = PathBuf::from(format!("{letter}:\\")).join("partwin-fs-marker.txt");
            if marker_content(&marker).as_deref() == Some(expected) {
                return Some(marker);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

fn env_disk_and_root() -> (u32, PathBuf, PathBuf) {
    let disk: u32 = std::env::var("PARTWIN_TEST_DISK")
        .expect("set PARTWIN_TEST_DISK")
        .parse()
        .expect("PARTWIN_TEST_DISK must be a number");
    let root = std::env::var("PARTWIN_TEST_VOLUME_ROOT").expect("set PARTWIN_TEST_VOLUME_ROOT");
    let volume_root = PathBuf::from(root);
    let marker = volume_root.join("partwin-fs-marker.txt");
    (disk, volume_root, marker)
}

fn fat_fsinfo(disk: u32, state: &PartitionState, boot: &FatBootSector) -> Option<FatFsInfo> {
    if boot.fat_type != FatType::Fat32 || boot.fsinfo_sector == 0 || boot.fsinfo_sector == 0xFFFF {
        return None;
    }
    let offset = state.offset + boot.fsinfo_sector as u64 * boot.bytes_per_sector as u64;
    let sector = read_raw(disk, offset, 512);
    fs::fat::parse_fsinfo(&sector)
}

/// FAT32 shrink + move on a scratch VHD.
///
/// Run elevated with `PARTWIN_TEST_DISK` and `PARTWIN_TEST_VOLUME_ROOT`
/// pointing to a mounted FAT32 volume on that scratch disk containing
/// `partwin-fs-marker.txt` with content `partwin-fat32`.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted FAT32 volume"]
fn fat32_shrink_and_move_on_physical_disk() {
    let (disk, _volume_root, marker) = env_disk_and_root();
    let expected = "partwin-fat32";
    assert_eq!(marker_content(&marker).as_deref(), Some(expected));

    let initial = read_state(disk);
    assert_eq!(initial.sector_size, 512);
    assert_eq!(fs::detect(&initial.boot), FilesystemKind::Fat);
    let fat = fs::fat::parse_boot_sector(&initial.boot).unwrap();
    assert_eq!(fat.fat_type, FatType::Fat32);
    assert_eq!(
        fat.hidden_sectors as u64,
        initial.offset / fat.bytes_per_sector as u64
    );
    let initial_free = fat_fsinfo(disk, &initial, &fat);
    println!(
        "initial: offset={} size={} total_sectors={} clusters={:?} fsinfo={:?}",
        initial.offset,
        initial.size,
        fat.total_sectors(),
        fat.cluster_count(),
        initial_free
    );

    let shrink_to = 48 * MIB;
    let new_total_sectors = shrink_to / fat.bytes_per_sector as u64;
    let new_clusters = fat.cluster_count_for_total(new_total_sectors).unwrap();
    let old_clusters = fat.cluster_count().unwrap();
    service::resize_physical_partition(disk, 1, shrink_to).expect("shrink FAT32 partition");

    let after_shrink = read_state(disk);
    assert_eq!(after_shrink.size, shrink_to);
    let fat_after = fs::fat::parse_boot_sector(&after_shrink.boot).unwrap();
    assert_eq!(fat_after.total_sectors(), new_total_sectors);
    assert_eq!(fat_after.cluster_count(), Some(new_clusters));
    let backup_sector = fat_after.backup_boot_sector_sector().unwrap();
    let backup_offset =
        after_shrink.offset + backup_sector * fat_after.bytes_per_sector as u64;
    let backup = read_raw(disk, backup_offset, 512);
    let backup_boot = fs::fat::parse_boot_sector(&backup).unwrap();
    assert!(fs::fat::same_volume(&fat_after, &backup_boot));
    assert_eq!(backup_boot.total_sectors(), new_total_sectors);

    let after_free = fat_fsinfo(disk, &after_shrink, &fat_after).unwrap();
    if let Some(before) = initial_free
        && before.free_count != 0xFFFF_FFFF
    {
        assert_eq!(
            after_free.free_count,
            before.free_count - (old_clusters - new_clusters)
        );
    }
    assert!(
        wait_for_marker(&marker, expected),
        "FAT32 volume/marker not accessible after shrink"
    );
    println!(
        "after shrink: size={} total_sectors={} clusters={:?} fsinfo={:?}",
        after_shrink.size,
        fat_after.total_sectors(),
        fat_after.cluster_count(),
        after_free
    );

    // Move forward by 1 MiB.
    service::move_physical_partition(disk, 1, MIB as i64).expect("move FAT32 partition");
    let after_move = read_state(disk);
    assert_eq!(after_move.offset, initial.offset + MIB);
    assert_eq!(after_move.size, shrink_to);
    let fat_moved = fs::fat::parse_boot_sector(&after_move.boot).unwrap();
    let new_lba = after_move.offset / fat_moved.bytes_per_sector as u64;
    assert_eq!(fat_moved.hidden_sectors as u64, new_lba);
    assert_eq!(fat_moved.total_sectors(), new_total_sectors);
    let backup_offset =
        after_move.offset + backup_sector * fat_moved.bytes_per_sector as u64;
    let backup = read_raw(disk, backup_offset, 512);
    let backup_boot = fs::fat::parse_boot_sector(&backup).unwrap();
    assert_eq!(backup_boot.hidden_sectors as u64, new_lba);
    assert_eq!(backup_boot.total_sectors(), new_total_sectors);
    assert!(fs::fat::same_volume(&fat_moved, &backup_boot));

    let found = wait_for_marker_anywhere(expected);
    assert!(found.is_some(), "moved FAT32 volume not accessible");
    println!(
        "after move: offset={} hidden={} mounted_at={}",
        after_move.offset,
        fat_moved.hidden_sectors,
        found.unwrap().display()
    );
}

fn exfat_region(disk: u32, offset: u64, bps: usize) -> Vec<u8> {
    read_raw(disk, offset, 24 * bps)
}

fn verify_exfat_region(region: &[u8], bps: usize) -> (ExfatBootSector, ExfatBootSector) {
    let primary_region = &region[..12 * bps];
    let backup_region = &region[12 * bps..];
    fs::exfat::verify_boot_region_checksum(primary_region, bps).unwrap();
    fs::exfat::verify_boot_region_checksum(backup_region, bps).unwrap();
    let primary = fs::exfat::parse_boot_sector(&primary_region[..512]).unwrap();
    let backup = fs::exfat::parse_boot_sector(&backup_region[..512]).unwrap();
    assert!(fs::exfat::same_volume(&primary, &backup));
    (primary, backup)
}

/// FAT32 grow on a scratch VHD.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted FAT32 volume"]
fn fat32_grow_on_physical_disk() {
    let (disk, _volume_root, marker) = env_disk_and_root();
    let expected = "partwin-fat32";
    assert_eq!(marker_content(&marker).as_deref(), Some(expected));

    let initial = read_state(disk);
    assert_eq!(initial.sector_size, 512);
    assert_eq!(fs::detect(&initial.boot), FilesystemKind::Fat);
    let fat = fs::fat::parse_boot_sector(&initial.boot).unwrap();
    assert_eq!(fat.fat_type, FatType::Fat32);
    let initial_free = fat_fsinfo(disk, &initial, &fat);
    let old_clusters = fat.cluster_count().unwrap();
    println!(
        "initial: size={} total_sectors={} clusters={} fsinfo={:?}",
        initial.size,
        fat.total_sectors(),
        old_clusters,
        initial_free
    );

    // Windows-formatted FAT32 leaves only a few unused FAT entries of slack;
    // grow within that slack (64 extra 512-byte clusters).
    let grow_to = initial.size + 32 * 1024;
    let new_total_sectors = grow_to / fat.bytes_per_sector as u64;
    let new_clusters = fat.cluster_count_for_total(new_total_sectors).unwrap();
    assert!(new_clusters > old_clusters);
    service::resize_physical_partition(disk, 1, grow_to).expect("grow FAT32 partition");

    let after = read_state(disk);
    assert_eq!(after.size, grow_to);
    let fat_after = fs::fat::parse_boot_sector(&after.boot).unwrap();
    assert_eq!(fat_after.total_sectors(), new_total_sectors);
    assert_eq!(fat_after.cluster_count(), Some(new_clusters));
    let backup_sector = fat_after.backup_boot_sector_sector().unwrap();
    let backup_offset =
        after.offset + backup_sector * fat_after.bytes_per_sector as u64;
    let backup_boot = fs::fat::parse_boot_sector(&read_raw(disk, backup_offset, 512)).unwrap();
    assert!(fs::fat::same_volume(&fat_after, &backup_boot));
    assert_eq!(backup_boot.total_sectors(), new_total_sectors);

    let after_free = fat_fsinfo(disk, &after, &fat_after).unwrap();
    if let Some(before) = initial_free
        && before.free_count != 0xFFFF_FFFF
    {
        assert_eq!(
            after_free.free_count,
            before.free_count + (new_clusters - old_clusters)
        );
    }
    assert!(
        wait_for_marker(&marker, expected),
        "FAT32 volume/marker not accessible after grow"
    );
    println!(
        "after grow: size={} total_sectors={} clusters={:?} fsinfo={:?}",
        after.size,
        fat_after.total_sectors(),
        fat_after.cluster_count(),
        after_free
    );

    // Growing beyond the capacity of the existing FAT must fail cleanly.
    let oversized = service::resize_physical_partition(disk, 1, 96 * MIB);
    assert!(oversized.is_err());
    assert_eq!(read_state(disk).size, grow_to);
}

/// exFAT grow on a scratch VHD.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted exFAT volume"]
fn exfat_grow_on_physical_disk() {
    let (disk, _volume_root, marker) = env_disk_and_root();
    let expected = "partwin-exfat";
    assert_eq!(marker_content(&marker).as_deref(), Some(expected));

    let initial = read_state(disk);
    assert_eq!(initial.sector_size, 512);
    assert_eq!(fs::detect(&initial.boot), FilesystemKind::ExFat);
    let boot = fs::exfat::parse_boot_sector(&initial.boot).unwrap();
    let bps = boot.bytes_per_sector() as usize;
    assert_eq!(bps, 512);
    println!(
        "initial exfat: size={} volume_length={} cluster_count={}",
        initial.size, boot.volume_length, boot.cluster_count
    );

    // Grow within the capacity of the existing FAT and allocation bitmap.
    let grow_to = 68 * MIB;
    let new_total_sectors = grow_to / bps as u64;
    let new_cluster_count = boot
        .cluster_count_for_volume_length(new_total_sectors)
        .unwrap();
    assert!(new_cluster_count > boot.cluster_count);
    service::resize_physical_partition(disk, 1, grow_to).expect("grow exFAT partition");

    let after = read_state(disk);
    assert_eq!(after.size, grow_to);
    let boot_after = fs::exfat::parse_boot_sector(&after.boot).unwrap();
    assert_eq!(boot_after.volume_length, new_total_sectors);
    assert_eq!(boot_after.cluster_count, new_cluster_count);
    let region = exfat_region(disk, after.offset, bps);
    let (primary, backup) = verify_exfat_region(&region, bps);
    assert_eq!(primary.volume_length, new_total_sectors);
    assert_eq!(backup.volume_length, new_total_sectors);
    assert_eq!(primary.cluster_count, new_cluster_count);
    assert_eq!(backup.cluster_count, new_cluster_count);

    assert!(
        wait_for_marker(&marker, expected),
        "exFAT volume/marker not accessible after grow"
    );
    println!(
        "after grow: size={} volume_length={} cluster_count={}",
        after.size, primary.volume_length, primary.cluster_count
    );
}

/// exFAT shrink on a scratch VHD.
///
/// Run elevated with `PARTWIN_TEST_DISK` and `PARTWIN_TEST_VOLUME_ROOT`
/// pointing to a mounted exFAT volume on that scratch disk containing
/// `partwin-fs-marker.txt` with content `partwin-exfat`.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted exFAT volume"]
fn exfat_shrink_on_physical_disk() {
    let (disk, _volume_root, marker) = env_disk_and_root();
    let expected = "partwin-exfat";
    assert_eq!(marker_content(&marker).as_deref(), Some(expected));

    let initial = read_state(disk);
    assert_eq!(initial.sector_size, 512);
    assert_eq!(fs::detect(&initial.boot), FilesystemKind::ExFat);
    let boot = fs::exfat::parse_boot_sector(&initial.boot).unwrap();
    let bps = boot.bytes_per_sector() as usize;
    assert_eq!(bps, 512);
    println!(
        "initial exfat: offset={} size={} volume_length={} cluster_count={} heap_offset={} spc={}",
        initial.offset,
        initial.size,
        boot.volume_length,
        boot.cluster_count,
        boot.cluster_heap_offset,
        boot.sectors_per_cluster()
    );
    let initial_region = exfat_region(disk, initial.offset, bps);
    verify_exfat_region(&initial_region, bps);

    let shrink_to = 48 * MIB;
    let new_total_sectors = shrink_to / bps as u64;
    let new_cluster_count = boot
        .cluster_count_for_volume_length(new_total_sectors)
        .unwrap();
    assert!(new_cluster_count < boot.cluster_count);

    service::resize_physical_partition(disk, 1, shrink_to).expect("shrink exFAT partition");
    let after_shrink = read_state(disk);
    assert_eq!(after_shrink.size, shrink_to);
    assert_eq!(after_shrink.offset, initial.offset);
    let boot_after = fs::exfat::parse_boot_sector(&after_shrink.boot).unwrap();
    assert_eq!(boot_after.volume_length, new_total_sectors);
    assert_eq!(boot_after.cluster_count, new_cluster_count);
    assert_eq!(boot_after.volume_serial, boot.volume_serial);

    let region = exfat_region(disk, after_shrink.offset, bps);
    let (primary, backup) = verify_exfat_region(&region, bps);
    assert_eq!(primary.volume_length, new_total_sectors);
    assert_eq!(backup.volume_length, new_total_sectors);
    assert_eq!(primary.cluster_count, new_cluster_count);
    assert_eq!(backup.cluster_count, new_cluster_count);

    assert!(
        wait_for_marker(&marker, expected),
        "exFAT volume/marker not accessible after shrink"
    );
    println!(
        "after shrink: size={} volume_length={} cluster_count={}",
        after_shrink.size, primary.volume_length, primary.cluster_count
    );

    // Growing back to the original size is possible within the existing
    // FAT/allocation bitmap capacity.
    service::resize_physical_partition(disk, 1, 64 * MIB).expect("grow exFAT back to 64 MiB");
    let after_regrow = read_state(disk);
    assert_eq!(after_regrow.size, 64 * MIB);
    let boot_regrown = fs::exfat::parse_boot_sector(&after_regrow.boot).unwrap();
    assert_eq!(boot_regrown.volume_length, 64 * MIB / 512);
    assert_eq!(boot_regrown.cluster_count, boot.cluster_count);
    let region = exfat_region(disk, after_regrow.offset, bps);
    verify_exfat_region(&region, bps);
    assert!(
        wait_for_marker(&marker, expected),
        "exFAT volume/marker not accessible after growing back"
    );

    // Growing beyond the capacity of the existing FAT must fail cleanly.
    let oversized = service::resize_physical_partition(disk, 1, 96 * MIB);
    assert!(oversized.is_err());
    assert_eq!(read_state(disk).size, 64 * MIB);
    assert!(
        wait_for_marker(&marker, expected),
        "exFAT volume/marker not accessible after rejected grow"
    );
}

/// exFAT move fixup on a scratch VHD.
///
/// Run elevated with `PARTWIN_TEST_DISK` and `PARTWIN_TEST_VOLUME_ROOT`
/// pointing to a mounted exFAT volume on that scratch disk containing
/// `partwin-fs-marker.txt` with content `partwin-exfat`.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted exFAT volume"]
fn exfat_move_on_physical_disk() {
    let (disk, _volume_root, marker) = env_disk_and_root();
    let expected = "partwin-exfat";
    assert_eq!(marker_content(&marker).as_deref(), Some(expected));

    let initial = read_state(disk);
    assert_eq!(initial.sector_size, 512);
    assert_eq!(fs::detect(&initial.boot), FilesystemKind::ExFat);
    let boot = fs::exfat::parse_boot_sector(&initial.boot).unwrap();
    let bps = boot.bytes_per_sector() as usize;
    assert_eq!(bps, 512);
    println!(
        "initial exfat: offset={} size={} partition_offset={} volume_length={} cluster_count={}",
        initial.offset,
        initial.size,
        boot.partition_offset,
        boot.volume_length,
        boot.cluster_count
    );
    assert_eq!(
        boot.partition_offset,
        initial.offset / bps as u64,
        "exFAT PartitionOffset should match the partition start sector"
    );
    let region = exfat_region(disk, initial.offset, bps);
    let (primary, backup) = verify_exfat_region(&region, bps);
    assert_eq!(primary.partition_offset, initial.offset / bps as u64);
    assert_eq!(backup.partition_offset, initial.offset / bps as u64);

    service::move_physical_partition(disk, 1, MIB as i64).expect("move exFAT partition");
    let after_move = read_state(disk);
    assert_eq!(after_move.offset, initial.offset + MIB);
    assert_eq!(after_move.size, initial.size);
    let new_lba = after_move.offset / bps as u64;
    let region = exfat_region(disk, after_move.offset, bps);
    let (primary, backup) = verify_exfat_region(&region, bps);
    assert_eq!(primary.partition_offset, new_lba);
    assert_eq!(backup.partition_offset, new_lba);
    assert_eq!(primary.volume_length, boot.volume_length);
    assert_eq!(primary.volume_serial, boot.volume_serial);

    let found = wait_for_marker_anywhere(expected);
    assert!(found.is_some(), "moved exFAT volume not accessible");
    println!(
        "after move: offset={} partition_offset={} mounted_at={}",
        after_move.offset,
        primary.partition_offset,
        found.unwrap().display()
    );
}
