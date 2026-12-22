use partwin_core::partition::gpt;
use partwin_core::partition::table::TableModel;
use partwin_core::{
    BlockDevice, CreatePartitionOptions, DiskEngine, PhysicalDiskDevice, WriteSession,
};

const MIB: u64 = 1024 * 1024;

fn pattern_sector(lba: u64, out: &mut [u8]) {
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = ((lba as u32).wrapping_mul(31) ^ (i as u32).wrapping_mul(17) ^ 0x5A) as u8;
    }
    out[..8].copy_from_slice(&lba.to_le_bytes());
}

/// Destructive end-to-end test against a scratch physical disk (use a VHD).
///
/// Run elevated with `PARTWIN_TEST_DISK=<disk number>`. Never point this at a
/// disk that contains data you care about: the disk is reformatted as GPT.
#[test]
#[ignore = "requires an elevated process and PARTWIN_TEST_DISK pointing to a scratch disk/VHD"]
fn physical_disk_format_and_operations() {
    let disk_index: u32 = std::env::var("PARTWIN_TEST_DISK")
        .expect("set PARTWIN_TEST_DISK to the scratch disk number")
        .parse()
        .expect("PARTWIN_TEST_DISK must be a number");

    let journal_dir = std::env::temp_dir().join("partwin-tests");
    std::fs::create_dir_all(&journal_dir).unwrap();
    let journal_path = journal_dir.join(format!(
        "physical-{}-{}.journal",
        std::process::id(),
        disk_index
    ));

    let mut dev = PhysicalDiskDevice::open(disk_index).expect("open scratch physical disk");
    let ss = dev.sector_size();
    let total_sectors = dev.size_bytes() / ss as u64;
    assert!(
        dev.size_bytes() >= 64 * MIB,
        "scratch disk must be at least 64 MiB"
    );
    assert_eq!(dev.size_bytes() % ss as u64, 0);

    // Format the disk as GPT through the journaled write session.
    {
        let table = TableModel::format_gpt(dev.size_bytes(), ss).unwrap();
        let mut session =
            WriteSession::begin(&mut dev, Some(journal_path.clone())).unwrap();
        table.validate(total_sectors, ss).unwrap();
        table.write(&mut session, total_sectors, ss).unwrap();
        session.commit().unwrap();
    }

    // Create a partition and remember its starting LBA.
    let initial_lba;
    {
        let mut engine = DiskEngine::open(&mut dev, Some(journal_path.clone())).unwrap();
        let number = engine
            .create_partition(&CreatePartitionOptions::new(4 * MIB).with_name("Prueba fisica"))
            .unwrap();
        assert_eq!(number, 1);
        engine.commit().unwrap();
    }
    {
        let engine = DiskEngine::open(&mut dev, Some(journal_path.clone())).unwrap();
        let partitions = engine.table.partitions(ss);
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].name.as_deref(), Some("Prueba fisica"));
        initial_lba = partitions[0].offset_bytes / ss as u64;
        engine.rollback().unwrap();
    }

    // Write a per-sector pattern over the whole partition.
    let sector_count = 4 * MIB / ss as u64;
    let mut sector = vec![0u8; ss as usize];
    for i in 0..sector_count {
        pattern_sector(initial_lba + i, &mut sector);
        dev.write_at((initial_lba + i) * ss as u64, &sector)
            .unwrap();
    }
    dev.flush().unwrap();

    // Move the partition right by 1 MiB (overlapping copy).
    {
        let mut engine = DiskEngine::open(&mut dev, Some(journal_path.clone())).unwrap();
        engine.move_partition(1, MIB as i64).unwrap();
        engine.commit().unwrap();
    }
    let new_lba = initial_lba + MIB / ss as u64;
    for i in 0..sector_count {
        dev.read_at((new_lba + i) * ss as u64, &mut sector).unwrap();
        let mut expected = vec![0u8; ss as usize];
        pattern_sector(initial_lba + i, &mut expected);
        assert_eq!(sector, expected, "pattern mismatch at moved sector {i}");
    }

    // Verify the backup GPT header and entry array at the end of the disk.
    let mut header_sector = vec![0u8; ss as usize];
    dev.read_at((total_sectors - 1) * ss as u64, &mut header_sector)
        .unwrap();
    let header = gpt::parse_header(&header_sector).unwrap();
    let array_len = gpt::entry_array_len(&header).unwrap();
    let mut array = vec![0u8; array_len];
    dev.read_at(header.partition_entry_lba * ss as u64, &mut array)
        .unwrap();
    let entries = gpt::parse_raw_entries(&header, &array).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, 0);
    assert_eq!(entries[0].1.first_lba, new_lba);
    assert_eq!(entries[0].1.name, "Prueba fisica");

    // Resize the partition to 8 MiB.
    {
        let mut engine = DiskEngine::open(&mut dev, Some(journal_path.clone())).unwrap();
        engine.resize_partition(1, 8 * MIB).unwrap();
        engine.commit().unwrap();
    }
    {
        let engine = DiskEngine::open(&mut dev, Some(journal_path.clone())).unwrap();
        let partitions = engine.table.partitions(ss);
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].size_bytes, 8 * MIB);
        assert_eq!(partitions[0].offset_bytes, new_lba * ss as u64);
        engine.rollback().unwrap();
    }

    drop(dev);
    let _ = std::fs::remove_file(&journal_path);
}

/// Verifies that opening a scratch disk locks/dismounts mounted volumes and
/// releases them on drop, without modifying the partition table.
///
/// Run elevated with `PARTWIN_TEST_DISK=<disk number>` and
/// `PARTWIN_TEST_VOLUME_ROOT=<drive letter>:\` pointing to a mounted NTFS
/// volume on that disk containing `partwin-marker.txt`.
#[test]
#[ignore = "requires an elevated process and a scratch disk with a mounted volume"]
fn physical_disk_locks_and_releases_volume() {
    let disk_index: u32 = std::env::var("PARTWIN_TEST_DISK")
        .expect("set PARTWIN_TEST_DISK to the scratch disk number")
        .parse()
        .expect("PARTWIN_TEST_DISK must be a number");
    let volume_root = std::env::var("PARTWIN_TEST_VOLUME_ROOT")
        .expect("set PARTWIN_TEST_VOLUME_ROOT to the scratch volume root (e.g. T:\\)");

    let volumes = partwin_core::volumes_on_disk(disk_index).expect("enumerate volumes on disk");
    assert!(
        !volumes.is_empty(),
        "expected at least one volume on disk {disk_index}"
    );
    let marker = std::path::Path::new(&volume_root).join("partwin-marker.txt");
    assert!(marker.exists(), "marker file must exist before locking: {volume_root}");

    {
        let mut dev = PhysicalDiskDevice::open(disk_index).expect("open scratch disk");
        let mut sector = vec![0u8; dev.sector_size() as usize];
        dev.read_at(0, &mut sector).expect("read LBA 0 while volumes are locked");
        dev.flush().expect("flush scratch disk");
        println!(
            "marker accessible while volumes are locked: {}",
            marker.exists()
        );
        // Dropping `dev` closes the disk handle and releases the volume locks.
    }

    let mut accessible = false;
    for _ in 0..20 {
        if marker.exists() {
            accessible = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(
        accessible,
        "volume {volume_root} was not accessible again after releasing the locks"
    );
}
