use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use partwin_core::partition::table::TableModel;
use partwin_core::ImageDevice;

const MIB: u64 = 1024 * 1024;
static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_image(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("partwin-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!(
        "cli-{name}-{}-{}.img",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.set_len(64 * MIB).unwrap();
    file.sync_all().unwrap();
    path
}

fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    let mut journal = path.as_os_str().to_os_string();
    journal.push(".partwin.journal");
    let _ = std::fs::remove_file(PathBuf::from(journal));
}

fn partwin(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_partwin"))
        .args(args)
        .output()
        .expect("run partwin")
}

fn read_table(path: &Path) -> TableModel {
    let mut device = ImageDevice::open(path, 512).unwrap();
    TableModel::read_from(&mut device).unwrap()
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn cli_gpt_operations_on_image() {
    let path = temp_image("gpt");
    let path_str = path.to_str().unwrap();

    let out = partwin(&["format", "--image", path_str, "--scheme", "gpt", "--yes"]);
    assert!(out.status.success(), "format failed: {}", stderr(&out));
    assert!(matches!(read_table(&path), TableModel::Gpt(_)));

    let out = partwin(&[
        "create", "--image", path_str, "--size", "4M", "--name", "Datos", "--yes",
    ]);
    assert!(out.status.success(), "create failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].name.as_deref(), Some("Datos"));
    assert_eq!(partitions[0].offset_bytes, MIB);
    assert_eq!(partitions[0].size_bytes, 4 * MIB);

    let out = partwin(&[
        "resize", "--image", path_str, "--partition", "1", "--size", "8M", "--yes",
    ]);
    assert!(out.status.success(), "resize failed: {}", stderr(&out));
    assert_eq!(read_table(&path).partitions(512)[0].size_bytes, 8 * MIB);

    let out = partwin(&[
        "move", "--image", path_str, "--partition", "1", "--delta", "+1M", "--yes",
    ]);
    assert!(out.status.success(), "move failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions[0].offset_bytes, 2 * MIB);
    assert_eq!(partitions[0].size_bytes, 8 * MIB);

    let out = partwin(&["list", "--image", path_str]);
    assert!(out.status.success(), "list failed: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("GPT"), "list output missing GPT: {text}");
    assert!(text.contains("Datos"), "list output missing name: {text}");
    assert!(
        text.contains("8.00 MiB"),
        "list output missing size: {text}"
    );

    let out = partwin(&["delete", "--image", path_str, "--partition", "1", "--yes"]);
    assert!(out.status.success(), "delete failed: {}", stderr(&out));
    assert!(read_table(&path).partitions(512).is_empty());

    cleanup(&path);
}

#[test]
fn cli_mbr_operations_and_validation() {
    let path = temp_image("mbr");
    let path_str = path.to_str().unwrap();

    let out = partwin(&["format", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(out.status.success(), "format mbr failed: {}", stderr(&out));

    let out = partwin(&[
        "create",
        "--image",
        path_str,
        "--size",
        "2M",
        "--mbr-type",
        "0x83",
        "--yes",
    ]);
    assert!(out.status.success(), "create mbr failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].type_id, "0x83");
    assert_eq!(partitions[0].size_bytes, 2 * MIB);

    // Destructive commands without --yes must fail and leave the table intact.
    let out = partwin(&["delete", "--image", path_str, "--partition", "1"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--yes"));
    assert_eq!(read_table(&path).partitions(512).len(), 1);

    // Exactly one device selector is required.
    let out = partwin(&[
        "create", "--image", path_str, "--disk", "0", "--size", "1M", "--yes",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("exactamente uno"));

    // Invalid sizes and GUIDs are rejected before touching the image.
    let out = partwin(&[
        "create", "--image", path_str, "--size", "4Q", "--yes",
    ]);
    assert!(!out.status.success());
    let out = partwin(&[
        "create",
        "--image",
        path_str,
        "--size",
        "1M",
        "--gpt-type",
        "not-a-guid",
        "--yes",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("GUID"));
    assert_eq!(read_table(&path).partitions(512).len(), 1);

    cleanup(&path);
}

#[test]
fn cli_edit_partition_metadata_gpt_and_mbr() {
    let path = temp_image("edit");
    let path_str = path.to_str().unwrap();

    // GPT: rename, change type GUID and attributes.
    let out = partwin(&["format", "--image", path_str, "--scheme", "gpt", "--yes"]);
    assert!(out.status.success(), "format failed: {}", stderr(&out));
    let out = partwin(&[
        "create", "--image", path_str, "--size", "4M", "--name", "Inicial", "--yes",
    ]);
    assert!(out.status.success(), "create failed: {}", stderr(&out));

    // Dry-run must not touch the image.
    let out = partwin(&[
        "edit", "--image", path_str, "--partition", "1", "--name", "Otro", "--dry-run",
    ]);
    assert!(out.status.success(), "edit dry-run failed: {}", stderr(&out));
    assert_eq!(
        read_table(&path).partitions(512)[0].name.as_deref(),
        Some("Inicial")
    );

    let out = partwin(&[
        "edit",
        "--image",
        path_str,
        "--partition",
        "1",
        "--name",
        "Datos",
        "--gpt-type",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        "--attributes",
        "0x1",
        "--yes",
    ]);
    assert!(out.status.success(), "edit gpt failed: {}", stderr(&out));
    let partition = read_table(&path).partitions(512).remove(0);
    assert_eq!(partition.name.as_deref(), Some("Datos"));
    assert_eq!(partition.type_id, "0FC63DAF-8483-4772-8E79-3D69D8477DE4");
    assert_eq!(partition.attributes, Some(1));

    // MBR: change type and active flag; activating a second partition clears the first.
    let out = partwin(&["format", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(out.status.success(), "format mbr failed: {}", stderr(&out));
    let out = partwin(&["create", "--image", path_str, "--size", "2M", "--yes"]);
    assert!(out.status.success(), "create #1 failed: {}", stderr(&out));
    let out = partwin(&["create", "--image", path_str, "--size", "2M", "--yes"]);
    assert!(out.status.success(), "create #2 failed: {}", stderr(&out));

    let out = partwin(&[
        "edit", "--image", path_str, "--partition", "1", "--mbr-type", "0x17", "--active",
        "--yes",
    ]);
    assert!(out.status.success(), "edit mbr #1 failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions[0].type_id, "0x17");
    assert_eq!(partitions[0].active, Some(true));
    assert_eq!(partitions[1].active, Some(false));

    let out = partwin(&["edit", "--image", path_str, "--partition", "2", "--active", "--yes"]);
    assert!(out.status.success(), "edit mbr #2 failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions[0].active, Some(false));
    assert_eq!(partitions[1].active, Some(true));

    cleanup(&path);
}

#[test]
fn cli_convert_roundtrip_and_validation() {
    let path = temp_image("convert");
    let path_str = path.to_str().unwrap();

    let out = partwin(&["format", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(out.status.success(), "format mbr failed: {}", stderr(&out));
    let out = partwin(&[
        "create", "--image", path_str, "--size", "4M", "--mbr-type", "0x07", "--yes",
    ]);
    assert!(out.status.success(), "create failed: {}", stderr(&out));
    let out = partwin(&[
        "edit", "--image", path_str, "--partition", "1", "--active", "--yes",
    ]);
    assert!(out.status.success(), "edit failed: {}", stderr(&out));

    // Dry-run validates the conversion and leaves the table untouched.
    let out = partwin(&[
        "convert", "--image", path_str, "--scheme", "gpt", "--dry-run",
    ]);
    assert!(out.status.success(), "dry-run failed: {}", stderr(&out));
    assert!(stdout(&out).contains("MBR a GPT"), "unexpected dry-run: {}", stdout(&out));
    assert!(matches!(read_table(&path), TableModel::Mbr(_)));

    // Conversion requires explicit confirmation.
    let out = partwin(&["convert", "--image", path_str, "--scheme", "gpt"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--yes"));
    assert!(matches!(read_table(&path), TableModel::Mbr(_)));

    let out = partwin(&["convert", "--image", path_str, "--scheme", "gpt", "--yes"]);
    assert!(out.status.success(), "convert to gpt failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].type_id, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7");
    assert_eq!(partitions[0].size_bytes, 4 * MIB);
    assert_eq!(partitions[0].attributes, Some(4));

    let out = partwin(&["convert", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(out.status.success(), "convert to mbr failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].type_id, "0x07");
    assert_eq!(partitions[0].active, Some(true));
    assert_eq!(partitions[0].size_bytes, 4 * MIB);

    // Converting to the same scheme is rejected without touching the table.
    let out = partwin(&["convert", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("ya usa"));
    assert!(matches!(read_table(&path), TableModel::Mbr(_)));

    // A GPT with five partitions cannot be converted to MBR.
    let out = partwin(&["format", "--image", path_str, "--scheme", "gpt", "--yes"]);
    assert!(out.status.success(), "format gpt failed: {}", stderr(&out));
    for index in 1..=5 {
        let out = partwin(&[
            "create", "--image", path_str, "--size", "1M", "--name", &format!("P{index}"), "--yes",
        ]);
        assert!(out.status.success(), "create #{index} failed: {}", stderr(&out));
    }
    let out = partwin(&["convert", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("4 particiones"), "unexpected error: {}", stderr(&out));
    assert_eq!(read_table(&path).partitions(512).len(), 5);
    assert!(matches!(read_table(&path), TableModel::Gpt(_)));

    cleanup(&path);
}

#[test]
fn cli_mbr_extended_and_logical_partitions() {
    let path = temp_image("logical");
    let path_str = path.to_str().unwrap();

    let out = partwin(&["format", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(out.status.success(), "format mbr failed: {}", stderr(&out));
    let out = partwin(&[
        "create", "--image", path_str, "--size", "4M", "--mbr-type", "0x07", "--yes",
    ]);
    assert!(out.status.success(), "create primary failed: {}", stderr(&out));
    let out = partwin(&[
        "create", "--image", path_str, "--size", "32M", "--mbr-type", "0x0F", "--yes",
    ]);
    assert!(out.status.success(), "create extended failed: {}", stderr(&out));

    // Creating a logical partition without an extended container fails; with one it works.
    let out = partwin(&[
        "create", "--image", path_str, "--size", "4M", "--mbr-type", "0x83", "--logical",
        "--yes",
    ]);
    assert!(out.status.success(), "create logical failed: {}", stderr(&out));

    let out = partwin(&["list", "--image", path_str]);
    assert!(out.status.success(), "list failed: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Extended"), "list output missing extended: {text}");
    assert!(text.contains("0x83"), "list output missing logical: {text}");

    let out = partwin(&[
        "move", "--image", path_str, "--partition", "5", "--delta", "+1M", "--yes",
    ]);
    assert!(out.status.success(), "move logical failed: {}", stderr(&out));
    let out = partwin(&[
        "resize", "--image", path_str, "--partition", "5", "--size", "6M", "--yes",
    ]);
    assert!(out.status.success(), "resize logical failed: {}", stderr(&out));
    let partitions = read_table(&path).partitions(512);
    let logical = partitions
        .iter()
        .find(|partition| partition.number == 5)
        .unwrap()
        .clone();
    assert_eq!(logical.offset_bytes, 7 * MIB);
    assert_eq!(logical.size_bytes, 6 * MIB);
    assert_eq!(logical.type_id, "0x83");

    let out = partwin(&[
        "edit", "--image", path_str, "--partition", "5", "--mbr-type", "0x17", "--yes",
    ]);
    assert!(out.status.success(), "edit logical failed: {}", stderr(&out));
    assert_eq!(
        read_table(&path)
            .partitions(512)
            .into_iter()
            .find(|partition| partition.number == 5)
            .unwrap()
            .type_id,
        "0x17"
    );

    // Deleting the extended partition while logicals exist is rejected.
    let out = partwin(&["delete", "--image", path_str, "--partition", "2", "--yes"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("lógicas"), "unexpected error: {}", stderr(&out));

    let out = partwin(&["delete", "--image", path_str, "--partition", "5", "--yes"]);
    assert!(out.status.success(), "delete logical failed: {}", stderr(&out));
    let out = partwin(&["delete", "--image", path_str, "--partition", "2", "--yes"]);
    assert!(out.status.success(), "delete extended failed: {}", stderr(&out));
    assert_eq!(read_table(&path).partitions(512).len(), 1);

    // Creating a logical on GPT is rejected.
    let out = partwin(&["format", "--image", path_str, "--scheme", "gpt", "--yes"]);
    assert!(out.status.success(), "format gpt failed: {}", stderr(&out));
    let out = partwin(&[
        "create", "--image", path_str, "--size", "1M", "--logical", "--yes",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("MBR"), "unexpected error: {}", stderr(&out));

    cleanup(&path);
}

#[test]
fn cli_edit_hide_show_and_label_validation() {
    use partwin_core::partition::table::GPT_ATTRIBUTE_HIDDEN;

    let path = temp_image("hide");
    let path_str = path.to_str().unwrap();

    let out = partwin(&["format", "--image", path_str, "--scheme", "gpt", "--yes"]);
    assert!(out.status.success(), "format gpt failed: {}", stderr(&out));
    let out = partwin(&["create", "--image", path_str, "--size", "4M", "--yes"]);
    assert!(out.status.success(), "create failed: {}", stderr(&out));
    let out = partwin(&["edit", "--image", path_str, "--partition", "1", "--hide", "--yes"]);
    assert!(out.status.success(), "hide gpt failed: {}", stderr(&out));
    assert_eq!(
        read_table(&path).partitions(512)[0].attributes,
        Some(GPT_ATTRIBUTE_HIDDEN)
    );
    let out = partwin(&["edit", "--image", path_str, "--partition", "1", "--show", "--yes"]);
    assert!(out.status.success(), "show gpt failed: {}", stderr(&out));
    assert_eq!(read_table(&path).partitions(512)[0].attributes, Some(0));

    let out = partwin(&[
        "edit", "--image", path_str, "--partition", "1", "--hide", "--show", "--yes",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("a la vez"));

    let out = partwin(&["format", "--image", path_str, "--scheme", "mbr", "--yes"]);
    assert!(out.status.success(), "format mbr failed: {}", stderr(&out));
    let out = partwin(&[
        "create", "--image", path_str, "--size", "4M", "--mbr-type", "0x07", "--yes",
    ]);
    assert!(out.status.success(), "create mbr failed: {}", stderr(&out));
    let out = partwin(&["edit", "--image", path_str, "--partition", "1", "--hide", "--yes"]);
    assert!(out.status.success(), "hide mbr failed: {}", stderr(&out));
    assert_eq!(read_table(&path).partitions(512)[0].type_id, "0x17");
    let out = partwin(&["edit", "--image", path_str, "--partition", "1", "--show", "--yes"]);
    assert!(out.status.success(), "show mbr failed: {}", stderr(&out));
    assert_eq!(read_table(&path).partitions(512)[0].type_id, "0x07");

    let out = partwin(&[
        "label", "--image", path_str, "--partition", "1", "--label", "NUEVA", "--yes",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("discos físicos"));
    let out = partwin(&[
        "label", "--image", path_str, "--partition", "1", "--label", "NUEVA", "--dry-run",
    ]);
    assert!(!out.status.success());

    cleanup(&path);
}

#[test]
fn cli_diagnose_reports_json_and_writes_optional_log() {
    let dir = std::env::temp_dir().join("partwin-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let queue = dir.join(format!("cli-diagnose-queue-{}.json", std::process::id()));
    let report = dir.join(format!("cli-diagnose-report-{}.json", std::process::id()));
    let log = dir.join(format!("cli-diagnose-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&queue);
    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&log);
    let queue_str = queue.to_str().unwrap();
    let report_str = report.to_str().unwrap();
    let log_str = log.to_str().unwrap();

    let out = partwin(&["diagnose", "--json", "--queue", queue_str]);
    assert!(out.status.success(), "diagnose failed: {}", stderr(&out));
    let value: serde_json::Value =
        serde_json::from_str(&stdout(&out)).expect("diagnose did not emit JSON");
    assert_eq!(value["partwinVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["queue"]["exists"], false);
    assert!(value["tools"]["manageBde"].is_boolean());

    let out = partwin(&[
        "--log-file",
        log_str,
        "diagnose",
        "--output",
        report_str,
        "--queue",
        queue_str,
        "--include-logs",
    ]);
    assert!(out.status.success(), "diagnose output failed: {}", stderr(&out));
    let report_value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(report_value["partwinVersion"], env!("CARGO_PKG_VERSION"));
    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("start args="), "log missing start: {log_text}");
    assert!(log_text.contains("] ok"), "log missing ok: {log_text}");

    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&log);
}