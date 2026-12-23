use std::sync::atomic::{AtomicU32, Ordering};

use partwin_core::image;
use partwin_core::{CreatePartitionOptions, ImageDevice, PartitionMetadataUpdate, PartitionTable};

const SECTOR: u32 = 512;
const MIB: u64 = 1024 * 1024;
const SIZE: u64 = 64 * MIB;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_image(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("partwin-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!(
        "image-service-{name}-{}-{}.img",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    drop(ImageDevice::create(&path, SIZE, SECTOR).unwrap());
    path
}

fn partition_count(path: &std::path::Path) -> usize {
    match image::list_image(path).unwrap().table {
        PartitionTable::Gpt(table) => table.partitions.len(),
        PartitionTable::Mbr(table) => table.partitions.len(),
        PartitionTable::Unknown => 0,
    }
}

#[test]
fn image_service_roundtrip_operations() {
    let path = temp_image("ops");
    image::format_image(&path, "mbr").unwrap();
    assert_eq!(partition_count(&path), 0);

    assert_eq!(
        image::create_image_partition(&path, &CreatePartitionOptions::new(4 * MIB)).unwrap(),
        1
    );
    image::edit_image_partition(
        &path,
        1,
        &PartitionMetadataUpdate {
            mbr_type: Some(0x17),
            hidden: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let info = image::list_image(&path).unwrap();
    match info.table {
        PartitionTable::Mbr(table) => {
            assert_eq!(table.partitions[0].type_id, "0x07");
            assert_eq!(table.partitions[0].size_bytes, 4 * MIB);
        }
        _ => panic!("expected MBR"),
    }

    image::resize_image_partition(&path, 1, 6 * MIB, false).unwrap();
    let outcome = image::convert_image_scheme(&path, "gpt").unwrap();
    assert_eq!(outcome.from, "mbr");
    assert_eq!(outcome.to, "gpt");
    assert_eq!(outcome.partitions, 1);
    assert!(matches!(
        image::list_image(&path).unwrap().table,
        PartitionTable::Gpt(_)
    ));

    image::convert_image_scheme(&path, "mbr").unwrap();
    image::delete_image_partition(&path, 1).unwrap();
    assert_eq!(partition_count(&path), 0);

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(image::journal_path(&path));
}
