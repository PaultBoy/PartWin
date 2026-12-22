use std::path::{Path, PathBuf};
use std::time::Duration;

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

fn read_raw_sector(disk: u32, offset: u64) -> Vec<u8> {
    let mut device = PhysicalDiskDevice::open_read_only(disk).expect("open disk read-only");
    let mut buffer = vec![0u8; device.sector_size() as usize];
    device.read_at(offset, &mut buffer).expect("read raw sector");
    buffer
}

fn marker_content(marker: &Path) -> Option<String> {
    std::fs::read_to_string(marker).ok().map(|text| text.trim().to_string())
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

/// Moving an MBR partition changes the Windows volume GUID (derived from the
/// partition start offset), so Windows may assign a new drive letter. Search
/// all letters for the marker file to verify the moved volume is still
/// mountable and contains its data.
fn wait_for_marker_anywhere(expected: &str) -> Option<PathBuf> {
    for _ in 0..40 {
        for letter in 'D'..='Z' {
            let root = PathBuf::from(format!("{letter}:\\"));
            let marker = root.join("partwin-ntfs-marker.txt");
            if marker_content(&marker).as_deref() == Some(expected) {
                return Some(marker);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

fn env_settings() -> (u32, PathBuf, PathBuf) {
    let disk: u32 = std::env::var("PARTWIN_TEST_DISK")
        .expect("set PARTWIN_TEST_DISK to the scratch disk number")
        .parse()
        .expect("PARTWIN_TEST_DISK must be a number");
    let volume_root = std::env::var("PARTWIN_TEST_VOLUME_ROOT")
        .expect("set PARTWIN_TEST_VOLUME_ROOT to the mounted NTFS volume root (e.g. T:\\)");
    let marker = Path::new(&volume_root).join("partwin-ntfs-marker.txt");
    (disk, PathBuf::from(volume_root), marker)
}

/// End-to-end NTFS filesystem-aware operations on a scratch VHD.
///
/// Run elevated with `PARTWIN_TEST_DISK` and `PARTWIN_TEST_VOLUME_ROOT`
/// pointing to a mounted NTFS volume on that scratch disk containing
/// `partwin-ntfs-marker.txt` with content `partwin-ntfs`.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted NTFS volume"]
fn ntfs_shrink_grow_and_move_on_physical_disk() {
    let (disk, _volume_root, marker) = env_settings();
    let expected = "partwin-ntfs";
    assert_eq!(
        marker_content(&marker).as_deref(),
        Some(expected),
        "marker file must exist before the test"
    );

    let initial = read_state(disk);
    assert_eq!(fs::detect(&initial.boot), FilesystemKind::Ntfs);
    assert_eq!(initial.sector_size, 512, "test expects a 512-byte sector disk");
    let ntfs = fs::ntfs::parse_boot_sector(&initial.boot).unwrap();
    assert_eq!(
        initial.offset / initial.sector_size as u64,
        ntfs.hidden_sectors as u64,
        "Windows-formatted NTFS hidden sectors should match the partition start LBA"
    );
    println!(
        "initial: offset={} size={} total_sectors={} hidden={}",
        initial.offset, initial.size, ntfs.total_sectors, ntfs.hidden_sectors
    );

    // 1. Shrink partition + NTFS filesystem to 64 MiB.
    let shrink_to = 64 * MIB;
    service::resize_physical_partition(disk, 1, shrink_to).expect("shrink NTFS partition");
    let after_shrink = read_state(disk);
    assert_eq!(after_shrink.size, shrink_to);
    assert_eq!(after_shrink.offset, initial.offset);
    let ntfs_shrunk = fs::ntfs::parse_boot_sector(&after_shrink.boot).unwrap();
    assert_eq!(
        ntfs_shrunk.total_sectors + 1,
        shrink_to / ntfs_shrunk.bytes_per_sector as u64
    );
    println!(
        "volumes after shrink: {:?}",
        partwin_core::volumes_on_disk(disk)
    );
    assert!(
        wait_for_marker(&marker, expected),
        "volume/marker not accessible after shrink"
    );
    println!(
        "after shrink: size={} total_sectors={}",
        after_shrink.size, ntfs_shrunk.total_sectors
    );

    // 2. Grow partition + NTFS filesystem to 96 MiB.
    let grow_to = 96 * MIB;
    service::resize_physical_partition(disk, 1, grow_to).expect("grow NTFS partition");
    let after_grow = read_state(disk);
    assert_eq!(after_grow.size, grow_to);
    assert_eq!(after_grow.offset, initial.offset);
    let ntfs_grown = fs::ntfs::parse_boot_sector(&after_grow.boot).unwrap();
    assert_eq!(
        ntfs_grown.total_sectors + 1,
        grow_to / ntfs_grown.bytes_per_sector as u64
    );
    assert!(
        wait_for_marker(&marker, expected),
        "volume/marker not accessible after grow"
    );
    println!(
        "after grow: size={} total_sectors={}",
        after_grow.size, ntfs_grown.total_sectors
    );

    // 3. Move the partition and its NTFS volume forward by 1 MiB.
    service::move_physical_partition(disk, 1, MIB as i64).expect("move NTFS partition");
    let after_move = read_state(disk);
    assert_eq!(after_move.offset, initial.offset + MIB);
    assert_eq!(after_move.size, grow_to);
    let ntfs_moved = fs::ntfs::parse_boot_sector(&after_move.boot).unwrap();
    let new_first_lba = after_move.offset / after_move.sector_size as u64;
    assert_eq!(ntfs_moved.hidden_sectors as u64, new_first_lba);
    assert_eq!(ntfs_moved.total_sectors, ntfs_grown.total_sectors);
    assert_eq!(ntfs_moved.volume_serial, ntfs_grown.volume_serial);

    let backup_offset = after_move.offset + after_move.size
        - ntfs_moved.bytes_per_sector as u64;
    let backup = read_raw_sector(disk, backup_offset);
    let backup_parsed = fs::ntfs::parse_boot_sector(&backup[..512]).unwrap();
    assert_eq!(backup_parsed.hidden_sectors as u64, new_first_lba);
    assert_eq!(backup_parsed.total_sectors, ntfs_grown.total_sectors);
    assert_eq!(backup_parsed.volume_serial, ntfs_grown.volume_serial);

    let found = wait_for_marker_anywhere(expected);
    assert!(
        found.is_some(),
        "moved NTFS volume was not mounted/accessible at any drive letter"
    );
    println!(
        "after move: offset={} size={} hidden={} mounted_at={}",
        after_move.offset,
        after_move.size,
        ntfs_moved.hidden_sectors,
        found.unwrap().display()
    );
}
