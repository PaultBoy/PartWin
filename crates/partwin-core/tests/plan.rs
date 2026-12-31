use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use partwin_core::plan::{self, CancelToken, PlanOperation, PlanProgress};
use partwin_core::{
    BlockDevice, CreatePartitionOptions, DiskEngine, ImageDevice, Journal, WriteSession,
};
use partwin_core::partition::table::TableModel;

const SECTOR: u32 = 512;
const MIB: u64 = 1024 * 1024;
const IMAGE_SIZE: u64 = 64 * MIB;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn test_paths(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join("partwin-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let unique = format!(
        "{name}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    (
        dir.join(format!("{unique}.img")),
        dir.join(format!("{unique}.journal")),
    )
}

fn new_mbr_image(path: &Path) -> ImageDevice {
    let _ = std::fs::remove_file(path);
    let mut dev = ImageDevice::create(path, IMAGE_SIZE, SECTOR).unwrap();
    let ss = dev.sector_size();
    let total_sectors = dev.size_bytes() / ss as u64;
    let table = TableModel::format_mbr();
    let mut session = WriteSession::begin(&mut dev, None).unwrap();
    table.validate(total_sectors, ss).unwrap();
    table.write(&mut session, total_sectors, ss).unwrap();
    session.commit().unwrap();
    dev
}

fn create_partition(dev: &mut ImageDevice, journal: &Path, size: u64) -> u32 {
    let mut engine = DiskEngine::open(dev, Some(journal.to_path_buf())).unwrap();
    let number = engine
        .create_partition(&CreatePartitionOptions::new(size).with_mbr_type(0x07))
        .unwrap();
    engine.commit().unwrap();
    number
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
    let mut buffer = vec![0u8; 256 * ss];
    let mut done = 0u64;
    while done < sectors {
        let count = (sectors - done).min(256);
        for i in 0..count {
            pattern_sector(
                start_lba + done + i,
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
    let mut buffer = vec![0u8; 256 * ss];
    let mut expected = vec![0u8; ss];
    let mut done = 0u64;
    while done < sectors {
        let count = (sectors - done).min(256);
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

fn cleanup(image: &Path, journal: &Path) {
    let _ = std::fs::remove_file(image);
    let _ = std::fs::remove_file(journal);
    let _ = std::fs::remove_file(journal.with_extension("move"));
    let _ = std::fs::remove_file(journal.with_extension("movechunk"));
    let _ = std::fs::remove_file(journal.with_extension("undo"));
    let _ = std::fs::remove_file(journal.with_extension("rollback"));
}

#[test]
fn plan_commits_all_operations_and_rolls_back_on_failure() {
    let (image, journal) = test_paths("plan-basic");
    let mut dev = new_mbr_image(&image);
    let token = CancelToken::new();
    let mut progress = |_p: PlanProgress| {};

    let create_ok = PlanOperation::Create(CreatePartitionOptions::new(4 * MIB));
    let create_too_large = PlanOperation::Create(CreatePartitionOptions::new(64 * MIB));

    // A failing second operation rolls back the first one as well.
    let err = plan::execute_plan(
        &mut dev,
        &journal,
        &[create_ok.clone(), create_too_large.clone()],
        &mut progress,
        &token,
    )
    .unwrap_err();
    assert!(err.to_string().contains("space") || err.to_string().contains("space"), "unexpected error: {err}");
    assert!(TableModel::read_from(&mut dev).unwrap().partitions(SECTOR).is_empty());
    assert!(!journal.exists());
    assert!(!journal.with_extension("undo").exists());

    // The same plan succeeds when every operation is valid.
    plan::execute_plan(
        &mut dev,
        &journal,
        &[
            create_ok,
            PlanOperation::Create(CreatePartitionOptions::new(8 * MIB)),
        ],
        &mut progress,
        &token,
    )
    .unwrap();
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(partitions.len(), 2);
    assert_eq!(partitions[0].size_bytes, 4 * MIB);
    assert_eq!(partitions[1].size_bytes, 8 * MIB);

    drop(dev);
    cleanup(&image, &journal);
}

#[test]
fn plan_rollback_restores_data_overwritten_by_a_completed_move() {
    let (image, journal) = test_paths("plan-move-rollback");
    let mut dev = new_mbr_image(&image);
    create_partition(&mut dev, &journal, 4 * MIB);
    let start_lba = MIB / SECTOR as u64;
    let sectors = (4 * MIB) / SECTOR as u64;
    write_pattern(&mut dev, start_lba, sectors);

    let token = CancelToken::new();
    let mut progress = |_p: PlanProgress| {};
    let ops = [
        PlanOperation::Move {
            partition_number: 1,
            delta_bytes: MIB as i64,
        },
        PlanOperation::Delete {
            partition_number: 9,
        },
    ];
    let err = plan::execute_plan(&mut dev, &journal, &ops, &mut progress, &token).unwrap_err();
    assert!(err.to_string().contains("no existe"), "unexpected error: {err}");

    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].offset_bytes, MIB);
    assert_pattern(&mut dev, start_lba, start_lba, sectors);
    assert!(!journal.with_extension("undo").exists());
    assert!(!journal.with_extension("move").exists());

    drop(dev);
    cleanup(&image, &journal);
}

#[test]
fn plan_cancel_during_move_reports_progress_and_restores_original_data() {
    let (image, journal) = test_paths("plan-cancel");
    let mut dev = new_mbr_image(&image);
    create_partition(&mut dev, &journal, 8 * MIB);
    let start_lba = MIB / SECTOR as u64;
    let sectors = (8 * MIB) / SECTOR as u64;
    write_pattern(&mut dev, start_lba, sectors);

    let token = CancelToken::new();
    let mut progress_events: Vec<PlanProgress> = Vec::new();
    let cancel_from_progress = CancelToken::new();
    let mut progress = |p: PlanProgress| {
        if p.phase == "copy" && p.completed_bytes > 0 && p.completed_bytes < p.total_bytes {
            cancel_from_progress.cancel();
        }
        progress_events.push(p);
    };
    let ops = [
        PlanOperation::Move {
            partition_number: 1,
            delta_bytes: MIB as i64,
        },
        PlanOperation::Create(CreatePartitionOptions::new(2 * MIB)),
    ];
    let err =
        plan::execute_plan(&mut dev, &journal, &ops, &mut progress, &cancel_from_progress)
            .unwrap_err();
    assert!(err.to_string().contains("cancelada"), "unexpected error: {err}");

    assert!(progress_events.iter().any(|p| p.kind == "move" && p.phase == "copy" && p.total_bytes > 0));
    assert!(!token.is_cancelled());
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].offset_bytes, MIB);
    assert_pattern(&mut dev, start_lba, start_lba, sectors);
    assert!(!journal.with_extension("undo").exists());
    assert!(!journal.with_extension("move").exists());

    drop(dev);
    cleanup(&image, &journal);
}

#[test]
fn plan_executes_chained_moves_in_order_and_preserves_data() {
    let (image, journal) = test_paths("plan-multi-move");
    let mut dev = new_mbr_image(&image);
    let first = create_partition(&mut dev, &journal, 4 * MIB);
    let second = create_partition(&mut dev, &journal, 4 * MIB);
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    let first_offset = partitions
        .iter()
        .find(|partition| partition.number == first)
        .unwrap()
        .offset_bytes;
    let second_offset = partitions
        .iter()
        .find(|partition| partition.number == second)
        .unwrap()
        .offset_bytes;
    assert_eq!(second_offset, first_offset + 4 * MIB);
    let sectors = (4 * MIB) / SECTOR as u64;
    let first_lba = first_offset / SECTOR as u64;
    let second_lba = second_offset / SECTOR as u64;
    write_pattern(&mut dev, first_lba, sectors);
    write_pattern(&mut dev, second_lba, sectors);

    let token = CancelToken::new();
    let mut progress = |_p: PlanProgress| {};
    let ops = [
        PlanOperation::Move {
            partition_number: second,
            delta_bytes: MIB as i64,
        },
        PlanOperation::Move {
            partition_number: first,
            delta_bytes: MIB as i64,
        },
    ];
    plan::execute_plan(&mut dev, &journal, &ops, &mut progress, &token).unwrap();

    let after = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(
        after
            .iter()
            .find(|partition| partition.number == first)
            .unwrap()
            .offset_bytes,
        first_offset + MIB
    );
    assert_eq!(
        after
            .iter()
            .find(|partition| partition.number == second)
            .unwrap()
            .offset_bytes,
        second_offset + MIB
    );
    assert_pattern(
        &mut dev,
        first_lba + MIB / SECTOR as u64,
        first_lba,
        sectors,
    );
    assert_pattern(
        &mut dev,
        second_lba + MIB / SECTOR as u64,
        second_lba,
        sectors,
    );
    assert!(!journal.exists());
    assert!(!journal.with_extension("undo").exists());
    assert!(!journal.with_extension("move").exists());
    assert!(!journal.with_extension("movechunk").exists());

    drop(dev);
    cleanup(&image, &journal);
}

#[test]
fn plan_rolls_back_chained_moves_and_restores_overwritten_data() {
    let (image, journal) = test_paths("plan-multi-move-rollback");
    let mut dev = new_mbr_image(&image);
    let first = create_partition(&mut dev, &journal, 4 * MIB);
    let second = create_partition(&mut dev, &journal, 4 * MIB);
    let partitions = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    let first_offset = partitions
        .iter()
        .find(|partition| partition.number == first)
        .unwrap()
        .offset_bytes;
    let second_offset = partitions
        .iter()
        .find(|partition| partition.number == second)
        .unwrap()
        .offset_bytes;
    let sectors = (4 * MIB) / SECTOR as u64;
    let first_lba = first_offset / SECTOR as u64;
    let second_lba = second_offset / SECTOR as u64;
    write_pattern(&mut dev, first_lba, sectors);
    write_pattern(&mut dev, second_lba, sectors);

    let token = CancelToken::new();
    let mut progress = |_p: PlanProgress| {};
    let ops = [
        PlanOperation::Move {
            partition_number: second,
            delta_bytes: MIB as i64,
        },
        PlanOperation::Move {
            partition_number: first,
            delta_bytes: MIB as i64,
        },
        PlanOperation::Delete {
            partition_number: 9,
        },
    ];
    let err = plan::execute_plan(&mut dev, &journal, &ops, &mut progress, &token).unwrap_err();
    assert!(err.to_string().contains("no existe"), "unexpected error: {err}");

    let after = TableModel::read_from(&mut dev).unwrap().partitions(SECTOR);
    assert_eq!(
        after
            .iter()
            .find(|partition| partition.number == first)
            .unwrap()
            .offset_bytes,
        first_offset
    );
    assert_eq!(
        after
            .iter()
            .find(|partition| partition.number == second)
            .unwrap()
            .offset_bytes,
        second_offset
    );
    assert_pattern(&mut dev, first_lba, first_lba, sectors);
    assert_pattern(&mut dev, second_lba, second_lba, sectors);
    assert!(!journal.exists());
    assert!(!journal.with_extension("undo").exists());
    assert!(!journal.with_extension("move").exists());
    assert!(!journal.with_extension("rollback").exists());

    drop(dev);
    cleanup(&image, &journal);
}

#[test]
fn plan_recovery_rolls_back_uncommitted_undo_and_discards_committed_undo() {
    let (image, journal) = test_paths("plan-recovery");
    let mut dev = new_mbr_image(&image);
    let sector = SECTOR as usize;
    let mut original_table = vec![0u8; sector];
    dev.read_at(0, &mut original_table).unwrap();
    let mut modified_table = original_table.clone();
    modified_table[0] ^= 0xFF;
    let data_offset = 2 * MIB;
    let mut original_data = vec![0u8; sector];
    for (index, byte) in original_data.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(13) ^ 0xA5;
    }
    let mut modified_data = original_data.clone();
    modified_data[0] ^= 0xFF;

    {
        let mut table_journal = Journal::create(Some(journal.clone())).unwrap();
        table_journal.record(0, &original_table).unwrap();
    }
    dev.write_at(0, &modified_table).unwrap();
    dev.flush().unwrap();
    {
        let mut undo = Journal::create(Some(plan::undo_journal_path(&journal))).unwrap();
        undo.record(data_offset, &original_data).unwrap();
    }
    dev.write_at(data_offset, &modified_data).unwrap();
    dev.flush().unwrap();
    std::fs::write(journal.with_extension("move"), b"dummy").unwrap();

    let (records, moved) = plan::recover_table_and_move(&mut dev, &journal).unwrap();
    assert_eq!((records, moved), (2, false));
    let mut actual_table = vec![0u8; sector];
    dev.read_at(0, &mut actual_table).unwrap();
    assert_eq!(actual_table, original_table);
    let mut actual_data = vec![0u8; sector];
    dev.read_at(data_offset, &mut actual_data).unwrap();
    assert_eq!(actual_data, original_data);
    assert!(!journal.exists());
    assert!(!plan::undo_journal_path(&journal).exists());
    assert!(!journal.with_extension("move").exists());

    {
        let mut undo = Journal::create(Some(plan::undo_journal_path(&journal))).unwrap();
        undo.record(data_offset, &original_data).unwrap();
    }
    dev.write_at(data_offset, &modified_data).unwrap();
    dev.flush().unwrap();
    let (records, moved) = plan::recover_table_and_move(&mut dev, &journal).unwrap();
    assert_eq!((records, moved), (0, false));
    dev.read_at(data_offset, &mut actual_data).unwrap();
    assert_eq!(actual_data, modified_data);
    assert!(!plan::undo_journal_path(&journal).exists());

    drop(dev);
    cleanup(&image, &journal);
}
