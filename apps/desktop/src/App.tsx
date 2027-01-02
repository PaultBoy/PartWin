import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./App.css";
import { DiskBar } from "./DiskBar";
import { ResizeBar, resizeBounds } from "./ResizeBar";
import { formatSigned, formatSize } from "./format";
import {
  detectLocale,
  translate,
  type Locale,
  type MessageKey,
  type Translate,
} from "./i18n";
import type { Disk, Partition, PendingMove } from "./types";

export type { Disk, Partition } from "./types";

type JournalRecovery = {
  diskIndex: number;
  restoredRecords: number;
  error: string | null;
};

type ConversionResult = {
  from: string;
  to: string;
  partitions: number;
};

type BackupInfo = {
  kind: string;
  compressed: boolean;
  sectorSize: number;
  payloadBytes: number;
  sourceOffset: number;
  sourcePartition: number;
  sha256: string;
};

type ClonePartitionResult = {
  sourcePartition: number;
  destPartition: number;
  bytesCopied: number;
  sha256: string;
};

type CloneDiskResult = {
  partitionsCopied: number;
  bytesCopied: number;
  sha256: string;
};

type CloneDiskPartitionLayout = {
  partitionNumber: number;
  name: string | null;
  typeId: string;
  typeName: string | null;
  resizable: boolean;
  sourceOffsetBytes: number;
  sourceSizeBytes: number;
  targetOffsetBytes: number;
  targetSizeBytes: number;
  deltaBytes: number;
  filesystem: string;
  resizeIssue: string | null;
};

type CloneDiskPreview = {
  partitions: number;
  bytesCopied: number;
  sourceSizeBytes: number;
  destSizeBytes: number;
  newIds: boolean;
  bootPartitions: boolean;
  resizeBytes: number;
  layout: CloneDiskPartitionLayout[];
};

type BackupResult = {
  info: BackupInfo;
  archiveBytes: number;
};

type RestoreResult = {
  kind: string;
  bytesWritten: number;
  destOffsetBytes: number;
  destPartition: number;
  newPartition: boolean;
  sha256: string;
};

type BcdRepairResult = {
  diskIndex: number;
  targetPartition: number;
  targetLetter: string | null;
  windowsPartition: number | null;
  windowsDir: string;
  firmware: string;
  bcdPath: string;
  bcdbootOutput: string;
  dryRun: boolean;
};

type SizeUnit = "MiB" | "GiB";

type PlanOperationDto =
  | {
      kind: "create";
      sizeBytes: number;
      name: string | null;
      alignmentBytes: number;
      gptTypeGuid: string | null;
      mbrType: number | null;
      logical: boolean;
    }
  | { kind: "delete"; partitionNumber: number }
  | { kind: "resizeTable"; partitionNumber: number; newSizeBytes: number }
  | { kind: "move"; partitionNumber: number; deltaBytes: number }
  | {
      kind: "edit";
      partitionNumber: number;
      name: string | null;
      gptTypeGuid: string | null;
      attributes: string | null;
      mbrType: number | null;
      active: boolean | null;
      hidden: boolean | null;
    };

type QueuedOperation = {
  id: number;
  targetKey: string;
  diskIndex: number;
  imagePath: string | null;
  label: string;
  operation: PlanOperationDto;
};

type PlanProgressEvent = {
  operationIndex: number;
  operationCount: number;
  kind: string;
  phase: string;
  completedBytes: number;
  totalBytes: number;
};

type OperationProgressEvent = {
  operation: string;
  phase: string;
  completedBytes: number;
  totalBytes: number;
};

function diskKey(disk: Disk): string {
  return disk.imagePath ? `image:${disk.imagePath}` : `disk:${disk.index}`;
}

function cloneResizeIssueMessage(
  partition: CloneDiskPartitionLayout,
  t: Translate,
): string | null {
  const vars = { partition: partition.partitionNumber };
  switch (partition.resizeIssue) {
    case "ntfs_shrink":
      return t("cloneDisk.issueNtfsShrink", vars);
    case "ntfs_image_grow":
      return t("cloneDisk.issueNtfsImageGrow", vars);
    case "exfat_tail":
      return t("cloneDisk.issueExfatTail", vars);
    case "unsupported_filesystem":
      return t("cloneDisk.issueUnsupported", vars);
    default:
      return null;
  }
}

function diskLabel(disk: Disk, t: Translate): string {
  return disk.imagePath
    ? t("target.image", { path: disk.imagePath })
    : t("target.disk", { index: disk.index });
}

function diskLabelOf(disk: Disk, t: Translate): string {
  return disk.imagePath
    ? t("target.ofImage", { path: disk.imagePath })
    : t("target.ofDisk", { index: disk.index });
}

function offsetAfterQueuedMoves(
  queue: QueuedOperation[],
  targetKey: string,
  partitionNumber: number,
  originalOffset: number,
): number {
  let offset = originalOffset;
  for (const item of queue) {
    if (item.targetKey !== targetKey) {
      continue;
    }
    if (item.operation.kind === "move" && item.operation.partitionNumber === partitionNumber) {
      offset = Math.max(0, offset + item.operation.deltaBytes);
    }
  }
  return offset;
}

let queueIdCounter = 0;

type DialogState =
  | { kind: "create"; disk: Disk }
  | { kind: "format"; disk: Disk; scheme: "gpt" | "mbr" }
  | { kind: "convert"; disk: Disk; scheme: "gpt" | "mbr" }
  | { kind: "delete"; disk: Disk; partition: Partition }
  | { kind: "resize"; disk: Disk; partition: Partition }
  | { kind: "move"; disk: Disk; partition: Partition }
  | { kind: "edit"; disk: Disk; partition: Partition }
  | { kind: "format-fs"; disk: Disk; partition: Partition }
  | { kind: "letter"; disk: Disk; partition: Partition }
  | { kind: "label"; disk: Disk; partition: Partition }
  | { kind: "clone"; disk: Disk; partition: Partition }
  | { kind: "clone-disk"; disk: Disk }
  | { kind: "backup"; disk: Disk; partition: Partition | null }
  | { kind: "repair-boot"; disk: Disk }
  | { kind: "restore" };

const GPT_TYPES: { id: string; labelKey: MessageKey }[] = [
  { id: "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", labelKey: "gpt.data" },
  { id: "C12A7328-F81F-11D2-BA4B-00A0C93EC93B", labelKey: "gpt.efi" },
  { id: "E3C9E316-0B5C-4DB8-817D-F92DF00215AE", labelKey: "gpt.msr" },
  { id: "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC", labelKey: "gpt.recovery" },
  { id: "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3", labelKey: "gpt.ldmMetadata" },
  { id: "AF9B60A0-1431-4F62-BC68-3311714A69AD", labelKey: "gpt.ldmData" },
  { id: "0FC63DAF-8483-4772-8E79-3D69D8477DE4", labelKey: "gpt.linuxFs" },
  { id: "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F", labelKey: "gpt.linuxSwap" },
  { id: "21686148-6449-6E6F-744E-656564454649", labelKey: "gpt.biosBoot" },
];

const MIB = 1024 * 1024;
const GIB = 1024 * MIB;

function schemeLabel(scheme: Disk["scheme"], t: Translate): string {
  switch (scheme) {
    case "gpt":
      return "GPT";
    case "mbr":
      return "MBR";
    default:
      return t("disk.schemeUnknown");
  }
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

function parseSizeInput(value: string, unit: SizeUnit): number | null {
  const numeric = Number(value.replace(",", "."));
  if (!Number.isFinite(numeric) || numeric <= 0) {
    return null;
  }
  const bytes = Math.round(numeric * (unit === "MiB" ? MIB : GIB));
  if (!Number.isSafeInteger(bytes) || bytes <= 0) {
    return null;
  }
  return bytes;
}

function sizeInputFromBytes(bytes: number): { value: string; unit: SizeUnit } {
  if (bytes >= GIB && bytes % MIB === 0) {
    const gib = Number((bytes / GIB).toFixed(6));
    if (Math.round(gib * GIB) === bytes) {
      return { value: String(gib), unit: "GiB" };
    }
  }
  if (bytes % MIB === 0) {
    return { value: String(bytes / MIB), unit: "MiB" };
  }
  return {
    value: Number((bytes / MIB).toFixed(8)).toString(),
    unit: "MiB",
  };
}

function progressPhaseLabel(phase: string, t: Translate): string {
  switch (phase) {
    case "preparing":
      return t("progress.phase.preparing");
    case "copying":
      return t("progress.phase.copying");
    case "relocating":
      return t("progress.phase.relocating");
    case "shrinking":
      return t("progress.phase.shrinking");
    case "growing":
      return t("progress.phase.growing");
    case "extendingFilesystem":
      return t("progress.phase.extendingFilesystem");
    case "updatingTable":
      return t("progress.phase.updatingTable");
    case "done":
      return t("progress.phase.done");
    default:
      return phase;
  }
}

function isBootPartition(partition: Partition): boolean {
  return (
    partition.active === true ||
    partition.typeId.toUpperCase() === "0XEF" ||
    partition.typeId.toUpperCase() === "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
  );
}

function isBootDisk(disk: Disk): boolean {
  return disk.partitions.some(isBootPartition);
}

function isExtendedPartition(partition: Partition): boolean {
  return ["0X05", "0X0F", "0X85"].includes(partition.typeId.toUpperCase());
}

function dialogTitle(dialog: DialogState, t: Translate): string {
  if (dialog.kind === "restore") {
    return t("dialog.restoreTitle");
  }
  const target = diskLabel(dialog.disk, t);
  const targetOf = diskLabelOf(dialog.disk, t);
  switch (dialog.kind) {
    case "create":
      return t("dialog.createTitle", { target });
    case "format":
      return t("dialog.formatTitle", { target, scheme: dialog.scheme.toUpperCase() });
    case "convert":
      return t("dialog.convertTitle", {
        target,
        from: dialog.disk.scheme.toUpperCase(),
        to: dialog.scheme.toUpperCase(),
      });
    case "delete":
      return t("dialog.deleteTitle", { number: dialog.partition.number, targetOf });
    case "resize":
      return t("dialog.resizeTitle", { number: dialog.partition.number, targetOf });
    case "move":
      return t("dialog.moveTitle", { number: dialog.partition.number, targetOf });
    case "edit":
      return t("dialog.editTitle", { number: dialog.partition.number, targetOf });
    case "format-fs":
      return t("dialog.formatFsTitle", { number: dialog.partition.number, targetOf });
    case "letter":
      return t("dialog.letterTitle", { number: dialog.partition.number, targetOf });
    case "label":
      return t("dialog.labelTitle", { number: dialog.partition.number, targetOf });
    case "clone":
      return t("dialog.cloneTitle", { number: dialog.partition.number, targetOf });
    case "clone-disk":
      return t("dialog.cloneDiskTitle", { target });
    case "backup":
      return dialog.partition
        ? t("dialog.backupPartitionTitle", { number: dialog.partition.number, targetOf })
        : dialog.disk.imagePath
          ? t("dialog.backupImageTitle", { path: dialog.disk.imagePath })
          : t("dialog.backupDiskTitle", { index: dialog.disk.index });
    case "repair-boot":
      return t("dialog.repairBootTitle", { targetOf });
  }
}

function confirmLabel(dialog: DialogState, t: Translate): string {
  switch (dialog.kind) {
    case "create":
      return t("confirm.create");
    case "format":
      return t("confirm.format");
    case "convert":
      return t("confirm.convert");
    case "delete":
      return t("confirm.delete");
    case "resize":
      return t("confirm.resize");
    case "move":
      return t("confirm.move");
    case "edit":
      return t("confirm.edit");
    case "format-fs":
      return t("confirm.formatFs");
    case "letter":
      return t("confirm.letter");
    case "label":
      return t("confirm.label");
    case "clone":
      return t("confirm.clone");
    case "clone-disk":
      return t("confirm.cloneDisk");
    case "backup":
      return t("confirm.backup");
    case "restore":
      return t("confirm.restore");
    case "repair-boot":
      return t("confirm.repairBoot");
  }
}

function isValidU64Input(value: string): boolean {
  const trimmed = value.trim();
  if (trimmed === "") return false;
  const isHex = /^0x[0-9a-f]+$/i.test(trimmed);
  if (!isHex && !/^\d+$/.test(trimmed)) return false;
  try {
    const parsed = BigInt(trimmed);
    return parsed >= 0n && parsed <= (1n << 64n) - 1n;
  } catch {
    return false;
  }
}

function parseMbrTypeInput(value: string): number | null {
  const trimmed = value.trim();
  const parsed = /^0x[0-9a-f]{1,2}$/i.test(trimmed)
    ? Number.parseInt(trimmed.slice(2), 16)
    : /^\d{1,3}$/.test(trimmed)
      ? Number.parseInt(trimmed, 10)
      : Number.NaN;
  return Number.isInteger(parsed) && parsed > 0 && parsed <= 255 ? parsed : null;
}

function App() {
  const [locale, setLocale] = useState<Locale>(() =>
    detectLocale(typeof navigator !== "undefined" ? navigator.language : ""),
  );
  const t = useCallback<Translate>(
    (key, vars) => translate(locale, key, vars),
    [locale],
  );

  const [disks, setDisks] = useState<Disk[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [recoveryNotice, setRecoveryNotice] = useState<string | null>(null);
  const [diagnosticNotice, setDiagnosticNotice] = useState<string | null>(null);
  const [version, setVersion] = useState("");
  const [loading, setLoading] = useState(true);
  const [dialog, setDialog] = useState<DialogState | null>(null);
  const [dialogError, setDialogError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [sizeValue, setSizeValue] = useState("1");
  const [sizeUnit, setSizeUnit] = useState<SizeUnit>("GiB");
  const [partitionName, setPartitionName] = useState("");
  const [createMbrType, setCreateMbrType] = useState("0x07");
  const [createGptType, setCreateGptType] = useState(GPT_TYPES[0].id);
  const [createLogical, setCreateLogical] = useState(false);
  const [alignmentBytes, setAlignmentBytes] = useState(MIB);
  const [editName, setEditName] = useState("");
  const [editGptType, setEditGptType] = useState(GPT_TYPES[0].id);
  const [editAttributes, setEditAttributes] = useState("0x0");
  const [editMbrType, setEditMbrType] = useState("0x07");
  const [editActive, setEditActive] = useState(false);
  const [editHidden, setEditHidden] = useState(false);
  const [volumeLabelValue, setVolumeLabelValue] = useState("");
  const [fsName, setFsName] = useState("ntfs");
  const [fsLabel, setFsLabel] = useState("");
  const [fsQuick, setFsQuick] = useState(true);
  const [fsForceDismount, setFsForceDismount] = useState(false);
  const [fsCloseHandles, setFsCloseHandles] = useState(false);
  const [driveLetterValue, setDriveLetterValue] = useState("");
  const [direction, setDirection] = useState<"forward" | "backward">("forward");
  const [queue, setQueue] = useState<QueuedOperation[]>([]);
  const [applyError, setApplyError] = useState<string | null>(null);
  const [applyingPlan, setApplyingPlan] = useState(false);
  const [planProgress, setPlanProgress] = useState<PlanProgressEvent | null>(null);
  const [operationProgress, setOperationProgress] = useState<OperationProgressEvent | null>(
    null,
  );
  const [images, setImages] = useState<Disk[]>([]);
  const imagePathsRef = useRef<string[]>([]);
  const [resizeTableOnly, setResizeTableOnly] = useState(false);
  const [resizeBytes, setResizeBytes] = useState(0);
  const [cloneDestKey, setCloneDestKey] = useState("");
  const [cloneDestPartition, setCloneDestPartition] = useState("");
  const [cloneName, setCloneName] = useState("");
  const [clonePreserveIds, setClonePreserveIds] = useState(false);
  const [cloneForceNewIds, setCloneForceNewIds] = useState(false);
  const [cloneResizeEnabled, setCloneResizeEnabled] = useState(true);
  const [cloneResizeShares, setCloneResizeShares] = useState<Record<number, number>>({});
  const [cloneDiskPreview, setCloneDiskPreview] = useState<CloneDiskPreview | null>(null);
  const [cloneDiskPreviewError, setCloneDiskPreviewError] = useState<string | null>(null);
  const [backupFile, setBackupFile] = useState("");
  const [backupCompress, setBackupCompress] = useState(true);
  const [restoreFile, setRestoreFile] = useState("");
  const [restoreInfo, setRestoreInfo] = useState<BackupInfo | null>(null);
  const [restoreDestKey, setRestoreDestKey] = useState("");
  const [restoreDestPartition, setRestoreDestPartition] = useState("");
  const [bcdWindowsPartition, setBcdWindowsPartition] = useState("");
  const [bcdWindowsDir, setBcdWindowsDir] = useState("");
  const [bcdFirmware, setBcdFirmware] = useState<"auto" | "uefi" | "bios" | "all">("auto");
  const [selection, setSelection] = useState<{
    targetKey: string;
    partitionNumber: number;
  } | null>(null);
  const allTargets = [...disks, ...images];

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const recoveries = await invoke<JournalRecovery[]>("recover_journals");
      const relevant = recoveries.filter(
        (recovery) => recovery.restoredRecords > 0 || recovery.error,
      );
      setRecoveryNotice(
        relevant.length === 0
          ? null
          : relevant
              .map((recovery) =>
                recovery.error
                  ? t("notice.journalError", {
                      index: recovery.diskIndex,
                      error: recovery.error,
                    })
                  : t("notice.journalRecovered", {
                      index: recovery.diskIndex,
                      count: recovery.restoredRecords,
                    }),
              )
              .join(" · "),
      );
      const physical = await invoke<Disk[]>("list_disks");
      const loadedImages = await Promise.all(
        imagePathsRef.current.map(async (path) => {
          try {
            return await invoke<Disk>("open_image", { path });
          } catch {
            return null;
          }
        }),
      );
      setDisks(physical);
      setImages(loadedImages.filter((disk): disk is Disk => disk !== null));
      setError(null);
    } catch (err) {
      setDisks([]);
      setError(String(err));
    } finally {
      setLoading(false);
    }
  }, [t]);

  const openImage = async () => {
    if (busy || applyingPlan) {
      return;
    }
    try {
      const path = await invoke<string | null>("pick_image_file");
      if (!path) {
        return;
      }
      const disk = await invoke<Disk>("open_image", { path });
      if (!imagePathsRef.current.includes(path)) {
        imagePathsRef.current = [...imagePathsRef.current, path];
      }
      setImages((current) => [
        ...current.filter((item) => item.imagePath !== path),
        disk,
      ]);
      setRecoveryNotice(t("notice.imageOpened", { path }));
      setError(null);
    } catch (err) {
      setError(String(err));
    }
  };

  const closeImage = (path: string) => {
    imagePathsRef.current = imagePathsRef.current.filter((item) => item !== path);
    setImages((current) => current.filter((item) => item.imagePath !== path));
    setQueue((current) => current.filter((item) => item.imagePath !== path));
  };

  const exportDiagnostics = async () => {
    if (busy || applyingPlan) {
      return;
    }
    try {
      const path = await invoke<string | null>("pick_diagnostics_save_file");
      if (!path) {
        return;
      }
      const written = await invoke<string>("export_diagnostics", { path });
      setDiagnosticNotice(t("notice.diagnosticsExported", { path: written }));
      setError(null);
    } catch (err) {
      setError(String(err));
    }
  };

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    void invoke<string>("app_version")
      .then(setVersion)
      .catch(() => {});
  }, []);

  useEffect(() => {
    let cancelled = false;
    void invoke<string>("system_locale")
      .then((tag) => {
        if (!cancelled && tag) {
          setLocale(detectLocale(tag));
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void listen<PlanProgressEvent>("plan-progress", (event) => {
      if (!disposed) {
        setPlanProgress(event.payload);
      }
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlisten = fn;
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void listen<OperationProgressEvent>("operation-progress", (event) => {
      if (!disposed) {
        setOperationProgress(event.payload);
      }
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlisten = fn;
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    if (!dialog || dialog.kind !== "clone-disk") {
      setCloneDiskPreview(null);
      setCloneDiskPreviewError(null);
      return;
    }
    const dest = [...disks, ...images].find(
      (target) => diskKey(target) === cloneDestKey,
    );
    if (!dest) {
      setCloneDiskPreview(null);
      setCloneDiskPreviewError(null);
      return;
    }
    let cancelled = false;
    const shares = Object.entries(cloneResizeShares).map(
      ([partitionNumber, weight]) => ({
        partitionNumber: Number(partitionNumber),
        weight,
      }),
    );
    const timer = window.setTimeout(() => {
      void invoke<CloneDiskPreview>("preview_clone_disk", {
        sourceDiskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
        sourceImagePath: dialog.disk.imagePath,
        destDiskIndex: dest.imagePath ? null : dest.index,
        destImagePath: dest.imagePath,
        newIds: !clonePreserveIds,
        resizePartitions: cloneResizeEnabled,
        shares,
      })
        .then((preview) => {
          if (!cancelled) {
            setCloneDiskPreview(preview);
            setCloneDiskPreviewError(null);
          }
        })
        .catch((err) => {
          if (!cancelled) {
            setCloneDiskPreview(null);
            setCloneDiskPreviewError(String(err));
          }
        });
    }, 120);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [
    dialog,
    cloneDestKey,
    clonePreserveIds,
    cloneResizeEnabled,
    cloneResizeShares,
    disks,
    images,
  ]);

  useEffect(() => {
    if (!dialog || dialog.kind !== "clone-disk" || !cloneDiskPreview) {
      return;
    }
    const resizable = cloneDiskPreview.layout.filter(
      (partition) => partition.resizable,
    );
    const expectedKeys = resizable
      .map((partition) => partition.partitionNumber)
      .sort((a, b) => a - b);
    const currentKeys = Object.keys(cloneResizeShares)
      .map(Number)
      .sort((a, b) => a - b);
    if (
      expectedKeys.length === currentKeys.length &&
      expectedKeys.every((number, index) => number === currentKeys[index])
    ) {
      return;
    }
    if (expectedKeys.length === 0) {
      if (currentKeys.length > 0) {
        setCloneResizeShares({});
      }
      return;
    }
    if (expectedKeys.length === 1) {
      setCloneResizeShares({ [expectedKeys[0]]: 100 });
      return;
    }
    const totalSize = resizable.reduce(
      (sum, partition) => sum + partition.sourceSizeBytes,
      0,
    );
    const next: Record<number, number> = {};
    if (totalSize <= 0) {
      const base = Math.floor(100 / resizable.length);
      const remainder = 100 - base * resizable.length;
      resizable.forEach((partition, index) => {
        next[partition.partitionNumber] =
          base + (index === resizable.length - 1 ? remainder : 0);
      });
    } else {
      const raw = resizable.map((partition) => ({
        number: partition.partitionNumber,
        value: (partition.sourceSizeBytes / totalSize) * 100,
      }));
      const floors = raw.map((entry) => Math.floor(entry.value));
      const remainder = 100 - floors.reduce((sum, value) => sum + value, 0);
      const order = raw
        .map((entry, index) => ({
          index,
          fraction: entry.value - Math.floor(entry.value),
        }))
        .sort((a, b) => b.fraction - a.fraction);
      for (let index = 0; index < remainder; index += 1) {
        floors[order[index % order.length].index] += 1;
      }
      for (let index = 0; index < floors.length; index += 1) {
        if (floors[index] === 0) {
          let donor = 0;
          for (let candidate = 1; candidate < floors.length; candidate += 1) {
            if (floors[candidate] > floors[donor]) {
              donor = candidate;
            }
          }
          if (floors[donor] > 1) {
            floors[donor] -= 1;
            floors[index] = 1;
          }
        }
      }
      resizable.forEach((partition, index) => {
        next[partition.partitionNumber] = floors[index];
      });
    }
    setCloneResizeShares(next);
  }, [dialog, cloneDiskPreview, cloneResizeShares]);

  useEffect(() => {
    if (!dialog) {
      return;
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !busy) {
        setDialog(null);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [dialog, busy]);

  const openDialog = (next: DialogState) => {
    setDialogError(null);
    setOperationProgress(null);
    setSizeValue("1");
    setSizeUnit("GiB");
    if (next.kind === "resize") {
      const formatted = sizeInputFromBytes(next.partition.sizeBytes);
      setResizeBytes(next.partition.sizeBytes);
      setSizeValue(formatted.value);
      setSizeUnit(formatted.unit);
    }
    setPartitionName("");
    setCreateMbrType("0x07");
    setCreateGptType(GPT_TYPES[0].id);
    setCreateLogical(false);
    setAlignmentBytes(MIB);
    setDirection("forward");
    setResizeTableOnly(false);
    if (next.kind === "edit") {
      setEditName(next.partition.name ?? "");
      setEditGptType(next.partition.typeId);
      setEditAttributes(next.partition.attributes ?? "0x0");
      setEditMbrType(next.partition.typeId);
      setEditActive(next.partition.active === true);
      setEditHidden(next.partition.hidden);
    }
    if (next.kind === "label") {
      setVolumeLabelValue("");
    }
    if (next.kind === "format-fs") {
      setFsName("ntfs");
      setFsLabel("");
      setFsQuick(true);
      setFsForceDismount(false);
      setFsCloseHandles(false);
    }
    if (next.kind === "letter") {
      setDriveLetterValue("");
    }
    if (next.kind === "clone" || next.kind === "clone-disk") {
      const candidates = allTargets.filter((target) => diskKey(target) !== diskKey(next.disk));
      setCloneDestKey(candidates[0] ? diskKey(candidates[0]) : "");
      setCloneDestPartition("");
      setCloneName("");
      setClonePreserveIds(isBootDisk(next.disk));
      setCloneForceNewIds(false);
    }
    if (next.kind === "clone-disk") {
      setCloneResizeEnabled(true);
      setCloneResizeShares({});
      setCloneDiskPreview(null);
      setCloneDiskPreviewError(null);
    }
    if (next.kind === "backup") {
      setBackupFile("");
      setBackupCompress(true);
    }
    if (next.kind === "restore") {
      setRestoreFile("");
      setRestoreInfo(null);
      setRestoreDestKey(allTargets[0] ? diskKey(allTargets[0]) : "");
      setRestoreDestPartition("");
    }
    if (next.kind === "repair-boot") {
      setBcdWindowsPartition("");
      setBcdWindowsDir("");
      setBcdFirmware("auto");
    }
    setDialog(next);
  };

  const closeDialog = () => {
    if (!busy) {
      setDialog(null);
      setDialogError(null);
    }
  };

  const updateCloneResizeShare = (partitionNumber: number, value: number) => {
    if (!dialog || dialog.kind !== "clone-disk" || !cloneDiskPreview) {
      return;
    }
    const resizable = cloneDiskPreview.layout
      .filter((partition) => partition.resizable)
      .map((partition) => partition.partitionNumber);
    if (resizable.length <= 1) {
      setCloneResizeShares({ [partitionNumber]: 100 });
      return;
    }
    const target = Math.min(100, Math.max(0, Math.round(value)));
    const others = resizable.filter((number) => number !== partitionNumber);
    const remaining = 100 - target;
    const currentOthers = others.map((number) => cloneResizeShares[number] ?? 0);
    const sumOthers = currentOthers.reduce((sum, weight) => sum + weight, 0);
    let allocations: number[];
    if (sumOthers <= 0) {
      const base = Math.floor(remaining / others.length);
      const remainder = remaining - base * others.length;
      allocations = others.map((_, index) =>
        base + (index === others.length - 1 ? remainder : 0),
      );
    } else {
      const raw = currentOthers.map((weight) => (weight / sumOthers) * remaining);
      const floors = raw.map((value) => Math.floor(value));
      const remainder = remaining - floors.reduce((sum, weight) => sum + weight, 0);
      const order = raw
        .map((value, index) => ({
          index,
          fraction: value - Math.floor(value),
        }))
        .sort((a, b) => b.fraction - a.fraction);
      for (let index = 0; index < remainder; index += 1) {
        floors[order[index % order.length].index] += 1;
      }
      allocations = floors;
    }
    const next: Record<number, number> = { [partitionNumber]: target };
    others.forEach((number, index) => {
      next[number] = allocations[index];
    });
    setCloneResizeShares(next);
  };

  const enqueueOperation = (
    disk: Disk,
    operation: PlanOperationDto,
    label: string,
  ) => {
    queueIdCounter += 1;
    const targetKey = diskKey(disk);
    setQueue((current) => [
      ...current,
      {
        id: queueIdCounter,
        targetKey,
        diskIndex: disk.index,
        imagePath: disk.imagePath,
        label,
        operation,
      },
    ]);
    setDialog(null);
    setDialogError(null);
    setApplyError(null);
  };

  const removeQueued = (id: number) => {
    setQueue((current) => current.filter((item) => item.id !== id));
  };

  const discardQueue = (targetKey: string) => {
    setQueue((current) => current.filter((item) => item.targetKey !== targetKey));
    setApplyError(null);
  };

  const applyQueued = async (disk: Disk) => {
    const targetKey = diskKey(disk);
    const pending = queue.filter((item) => item.targetKey === targetKey);
    if (pending.length === 0 || applyingPlan || busy) {
      return;
    }
    setApplyingPlan(true);
    setPlanProgress(null);
    setApplyError(null);
    try {
      await invoke("apply_plan", {
        diskIndex: disk.imagePath ? null : disk.index,
        imagePath: disk.imagePath,
        operations: pending.map((item) => item.operation),
      });
      setQueue((current) => current.filter((item) => item.targetKey !== targetKey));
      setRecoveryNotice(
        t(
          pending.length === 1 ? "notice.planAppliedOne" : "notice.planAppliedMany",
          { target: diskLabel(disk, t), count: pending.length },
        ),
      );
      await refresh();
    } catch (err) {
      const message = String(err);
      if (message.includes("cancelada")) {
        setApplyError(t("notice.planCanceled"));
      } else {
        setApplyError(t("notice.planFailed", { message }));
      }
      await refresh();
    } finally {
      setApplyingPlan(false);
      setPlanProgress(null);
    }
  };

  const cancelPlan = async () => {
    try {
      await invoke("cancel_plan");
    } catch {
      // Ignore cancellation request failures; the plan will finish normally.
    }
  };

  const execute = async () => {
    if (!dialog || busy) {
      return;
    }
    setDialogError(null);

    const bytes = parseSizeInput(sizeValue, sizeUnit);
    let command: string;
    let args: Record<string, unknown>;

    switch (dialog.kind) {
      case "create": {
        if (bytes === null) {
          setDialogError(t("error.invalidSize"));
          return;
        }
        let mbrType: number | null = null;
        let logical = false;
        if (dialog.disk.scheme === "mbr") {
          const parsedMbrType = parseMbrTypeInput(createMbrType);
          if (parsedMbrType === null) {
            setDialogError(t("error.invalidMbrType"));
            return;
          }
          mbrType = parsedMbrType;
          logical = createLogical;
        }
        const name = partitionName.trim() || null;
        const extra = logical
          ? t("queue.logicalSuffix")
          : mbrType !== null && [0x05, 0x0f, 0x85].includes(mbrType)
            ? t("queue.extendedSuffix")
            : "";
        enqueueOperation(
          dialog.disk,
          {
            kind: "create",
            sizeBytes: bytes,
            name,
            alignmentBytes,
            gptTypeGuid: dialog.disk.scheme === "gpt" ? createGptType : null,
            mbrType,
            logical,
          },
          t("queue.createLabel", {
            size: formatSize(bytes),
            name: name ? ` "${name}"` : "",
            extra,
          }),
        );
        return;
      }
      case "letter": {
        const trimmed = driveLetterValue.trim();
        if (trimmed !== "" && !/^[A-Za-z]$/.test(trimmed)) {
          setDialogError(t("error.invalidDriveLetter"));
          return;
        }
        command = "set_partition_drive_letter";
        args = {
          diskIndex: dialog.disk.index,
          partitionNumber: dialog.partition.number,
          letter: trimmed === "" ? null : trimmed.toUpperCase(),
        };
        break;
      }
      case "format-fs":
        command = "format_partition_filesystem";
        args = {
          diskIndex: dialog.disk.index,
          partitionNumber: dialog.partition.number,
          filesystem: fsName,
          label: fsLabel.trim(),
          quick: fsQuick,
          forceDismount: fsForceDismount,
          closeHandles: fsCloseHandles,
        };
        break;
      case "edit": {
        if (dialog.disk.scheme === "gpt") {
          if (!isValidU64Input(editAttributes)) {
            setDialogError(t("error.invalidAttributes"));
            return;
          }
          enqueueOperation(
            dialog.disk,
            {
              kind: "edit",
              partitionNumber: dialog.partition.number,
              name: editName,
              gptTypeGuid: editGptType,
              attributes: editAttributes.trim(),
              mbrType: null,
              active: null,
              hidden: editHidden,
            },
            t("queue.editLabel", { number: dialog.partition.number }),
          );
        } else if (dialog.disk.scheme === "mbr") {
          const mbrType = parseMbrTypeInput(editMbrType);
          if (mbrType === null) {
            setDialogError(t("error.invalidMbrTypeSimple"));
            return;
          }
          enqueueOperation(
            dialog.disk,
            {
              kind: "edit",
              partitionNumber: dialog.partition.number,
              name: null,
              gptTypeGuid: null,
              attributes: null,
              mbrType,
              active: dialog.partition.number <= 4 ? editActive : null,
              hidden: editHidden,
            },
            t("queue.editLabel", { number: dialog.partition.number }),
          );
        } else {
          setDialogError(t("error.unsupportedScheme"));
        }
        return;
      }
      case "label":
        command = "set_partition_volume_label";
        args = {
          diskIndex: dialog.disk.index,
          partitionNumber: dialog.partition.number,
          label: volumeLabelValue.trim(),
        };
        break;
      case "clone": {
        const dest = allTargets.find((target) => diskKey(target) === cloneDestKey);
        if (!dest) {
          setDialogError(t("error.pickCloneDest"));
          return;
        }
        const rawPartition = cloneDestPartition.trim();
        let destPartition: number | null = null;
        if (rawPartition !== "") {
          if (!/^\d+$/.test(rawPartition) || Number(rawPartition) < 1) {
            setDialogError(t("error.invalidDestPartition"));
            return;
          }
          destPartition = Number(rawPartition);
        }
        command = "clone_partition";
        args = {
          sourceDiskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
          sourceImagePath: dialog.disk.imagePath,
          sourcePartition: dialog.partition.number,
          destDiskIndex: dest.imagePath ? null : dest.index,
          destImagePath: dest.imagePath,
          destPartition,
          name: cloneName.trim() || null,
        };
        break;
      }
      case "clone-disk": {
        const dest = allTargets.find((target) => diskKey(target) === cloneDestKey);
        if (!dest) {
          setDialogError(t("error.pickCloneDest"));
          return;
        }
        if (cloneResizeEnabled && cloneDiskPreviewError) {
          setDialogError(cloneDiskPreviewError);
          return;
        }
        if (cloneResizeEnabled && cloneResizeIssues.length > 0) {
          setDialogError(cloneResizeIssues[0].message);
          return;
        }
        command = "clone_disk";
        args = {
          sourceDiskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
          sourceImagePath: dialog.disk.imagePath,
          destDiskIndex: dest.imagePath ? null : dest.index,
          destImagePath: dest.imagePath,
          newIds: !clonePreserveIds,
          forceNewIds: cloneForceNewIds,
          resizePartitions: cloneResizeEnabled,
          shares: Object.entries(cloneResizeShares).map(([partitionNumber, weight]) => ({
            partitionNumber: Number(partitionNumber),
            weight,
          })),
        };
        break;
      }
      case "backup":
        if (backupFile.trim() === "") {
          setDialogError(t("error.pickBackupFile"));
          return;
        }
        command = "create_backup";
        args = {
          sourceDiskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
          sourceImagePath: dialog.disk.imagePath,
          partition: dialog.partition ? dialog.partition.number : null,
          file: backupFile.trim(),
          compress: backupCompress,
        };
        break;
      case "repair-boot": {
        const rawPartition = bcdWindowsPartition.trim();
        let windowsPartition: number | null = null;
        if (rawPartition !== "") {
          if (!/^\d+$/.test(rawPartition) || Number(rawPartition) < 1) {
            setDialogError(t("error.invalidPartition"));
            return;
          }
          windowsPartition = Number(rawPartition);
        }
        command = "repair_boot";
        args = {
          diskIndex: dialog.disk.index,
          partition: windowsPartition,
          windowsDir: bcdWindowsDir.trim() || null,
          firmware: bcdFirmware === "auto" ? null : bcdFirmware,
        };
        break;
      }
      case "restore": {
        if (restoreFile.trim() === "") {
          setDialogError(t("error.pickRestoreFile"));
          return;
        }
        const dest = allTargets.find((target) => diskKey(target) === restoreDestKey);
        if (!dest) {
          setDialogError(t("error.pickRestoreDest"));
          return;
        }
        const rawPartition = restoreInfo?.kind === "disco" ? "" : restoreDestPartition.trim();
        let destPartition: number | null = null;
        if (rawPartition !== "") {
          if (!/^\d+$/.test(rawPartition) || Number(rawPartition) < 1) {
            setDialogError(t("error.invalidDestPartition"));
            return;
          }
          destPartition = Number(rawPartition);
        }
        command = "restore_backup";
        args = {
          file: restoreFile.trim(),
          destDiskIndex: dest.imagePath ? null : dest.index,
          destImagePath: dest.imagePath,
          destPartition,
        };
        break;
      }
      case "format":
        command = "format_disk";
        args = {
          diskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
          imagePath: dialog.disk.imagePath,
          scheme: dialog.scheme,
        };
        break;
      case "convert":
        command = "convert_disk";
        args = {
          diskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
          imagePath: dialog.disk.imagePath,
          scheme: dialog.scheme,
        };
        break;
      case "delete":
        enqueueOperation(
          dialog.disk,
          {
            kind: "delete",
            partitionNumber: dialog.partition.number,
          },
          t("queue.deleteLabel", { number: dialog.partition.number }),
        );
        return;
      case "resize": {
        if (bytes === null) {
          setDialogError(t("error.invalidNewSize"));
          return;
        }
        const bounds = resizeBounds(dialog.disk, dialog.partition);
        if (bytes < bounds.minBytes || bytes > bounds.maxBytes) {
          setDialogError(
            t("error.resizeOutOfRange", {
              min: formatSize(bounds.minBytes),
              max: formatSize(bounds.maxBytes),
            }),
          );
          return;
        }
        command = "resize_partition";
        args = {
          diskIndex: dialog.disk.imagePath ? null : dialog.disk.index,
          imagePath: dialog.disk.imagePath,
          partitionNumber: dialog.partition.number,
          newSizeBytes: bytes,
          tableOnly: dialog.disk.imagePath ? resizeTableOnly : false,
        };
        break;
      }
      case "move": {
        if (bytes === null) {
          setDialogError(t("error.invalidDelta"));
          return;
        }
        const deltaBytes = direction === "forward" ? bytes : -bytes;
        enqueueOperation(
          dialog.disk,
          {
            kind: "move",
            partitionNumber: dialog.partition.number,
            deltaBytes,
          },
          t("queue.moveLabel", {
            number: dialog.partition.number,
            delta: formatSigned(deltaBytes),
          }),
        );
        return;
      }
    }

    const progressCommands = new Set([
      "resize_partition",
      "clone_partition",
      "clone_disk",
      "create_backup",
      "restore_backup",
    ]);
    if (progressCommands.has(command)) {
      setOperationProgress({
        operation: command,
        phase: "preparing",
        completedBytes: 0,
        totalBytes: 0,
      });
    } else {
      setOperationProgress(null);
    }
    setBusy(true);
    try {
      const result = await invoke<unknown>(command, args);
      let successNotice: string | null = null;
      if (dialog.kind === "format-fs" && Array.isArray(result) && result.length > 0) {
        successNotice = (t("notice.formatCompleted", { apps: result.join(", ") }));
      }
      if (dialog.kind === "convert" && result && typeof result === "object") {
        const conversion = result as ConversionResult;
        successNotice =           t("notice.converted", {
            target: diskLabel(dialog.disk, t),
            from: conversion.from.toUpperCase(),
            to: conversion.to.toUpperCase(),
            count: conversion.partitions,
          });
      }
      if (dialog.kind === "clone" && result && typeof result === "object") {
        const clone = result as ClonePartitionResult;
        successNotice =           t("notice.clonePartition", {
            source: clone.sourcePartition,
            dest: clone.destPartition,
            size: formatSize(clone.bytesCopied),
            hash: clone.sha256.slice(0, 16),
          });
      }
      if (dialog.kind === "clone-disk" && result && typeof result === "object") {
        const clone = result as CloneDiskResult;
        successNotice =           t("notice.cloneDisk", {
            count: clone.partitionsCopied,
            size: formatSize(clone.bytesCopied),
            hash: clone.sha256.slice(0, 16),
          });
      }
      if (dialog.kind === "backup" && result && typeof result === "object") {
        const backup = result as BackupResult;
        successNotice =           t("notice.backupCreated", {
            file: backupFile.trim(),
            size: formatSize(backup.info.payloadBytes),
            archive: formatSize(backup.archiveBytes),
            hash: backup.info.sha256.slice(0, 16),
          });
      }
      if (dialog.kind === "repair-boot" && result && typeof result === "object") {
        const repair = result as BcdRepairResult;
        successNotice =           t("notice.repairBoot", {
            partition: repair.targetPartition,
            targetOf: diskLabelOf(dialog.disk, t),
            firmware: repair.firmware,
            path: repair.bcdPath,
          });
      }
      if (dialog.kind === "restore" && result && typeof result === "object") {
        const restore = result as RestoreResult;
        successNotice =           restore.kind === "disco"
            ? t("notice.restoreDisk", {
                size: formatSize(restore.bytesWritten),
                hash: restore.sha256.slice(0, 16),
              })
            : t("notice.restorePartition", {
                number: restore.destPartition,
                isNew: restore.newPartition ? t("notice.newPartitionSuffix") : "",
                size: formatSize(restore.bytesWritten),
                hash: restore.sha256.slice(0, 16),
              });
      }
      setDialog(null);
      await refresh();
      if (successNotice) {
        setRecoveryNotice(successNotice);
      }
    } catch (err) {
      setDialogError(String(err));
    } finally {
      setBusy(false);
      setOperationProgress(null);
    }
  };

  const dangerDialog =
    dialog?.kind === "format" ||
    dialog?.kind === "delete" ||
    dialog?.kind === "convert" ||
    dialog?.kind === "clone" ||
    dialog?.kind === "clone-disk" ||
    dialog?.kind === "repair-boot" ||
    dialog?.kind === "restore";

  const operations = dialog ? dialogTitle(dialog, t) : null;
  const resizeDialogBounds =
    dialog && dialog.kind === "resize" ? resizeBounds(dialog.disk, dialog.partition) : null;
  const resizeSelectedBytes =
    dialog && dialog.kind === "resize" && resizeDialogBounds
      ? clamp(
          parseSizeInput(sizeValue, sizeUnit) ?? resizeBytes,
          resizeDialogBounds.minBytes,
          resizeDialogBounds.maxBytes,
        )
      : 0;
  const cloneResizableLayout =
    cloneDiskPreview?.layout.filter((partition) => partition.resizable) ?? [];
  const cloneShareTotal = cloneResizableLayout.reduce(
    (sum, partition) => sum + (cloneResizeShares[partition.partitionNumber] ?? 0),
    0,
  );
  const cloneResizeIssues = cloneResizeEnabled
    ? cloneResizableLayout.flatMap((partition) => {
        const message = cloneResizeIssueMessage(partition, t);
        return message ? [{ partition, message }] : [];
      })
    : [];

  return (
    <main className="app">
      <header className="app-header">
        <div>
          <h1>PartWin</h1>
          <p>
            {t("app.subtitle")}
            {version ? ` · v${version}` : ""}
          </p>
        </div>
        <div className="button-group">
          <button
            type="button"
            onClick={() => void openImage()}
            disabled={busy || applyingPlan}
          >
            {t("header.openImage")}
          </button>
          <button
            type="button"
            onClick={() => openDialog({ kind: "restore" })}
            disabled={busy || applyingPlan}
          >
            {t("header.restoreBackup")}
          </button>
          <button
            type="button"
            onClick={() => void exportDiagnostics()}
            disabled={busy || applyingPlan}
          >
            {t("header.diagnostics")}
          </button>
          <button
            type="button"
            onClick={() => void refresh()}
            disabled={loading || busy || applyingPlan}
          >
            {loading ? t("header.refreshing") : t("header.refresh")}
          </button>
        </div>
      </header>

      {recoveryNotice && (
        <div className="notice" role="status">
          {recoveryNotice}
        </div>
      )}

      {diagnosticNotice && (
        <div className="notice" role="status">
          {diagnosticNotice}
        </div>
      )}

      {error && (
        <div className="error" role="alert">
          {error}
        </div>
      )}

      {!loading && !error && disks.length === 0 && images.length === 0 && (
        <p className="empty">{t("disk.empty")}</p>
      )}

      <section className="disks">
        {[...disks, ...images].map((disk) => {
          const targetKey = diskKey(disk);
          const diskQueue = queue.filter((item) => item.targetKey === targetKey);
          const hasQueue = diskQueue.length > 0;
          const pendingMoves: PendingMove[] = diskQueue.flatMap((item) =>
            item.operation.kind === "move"
              ? [
                  {
                    partitionNumber: item.operation.partitionNumber,
                    deltaBytes: item.operation.deltaBytes,
                  },
                ]
              : [],
          );
          const selectedPartition =
            selection && selection.targetKey === targetKey
              ? disk.partitions.find((partition) => partition.number === selection.partitionNumber) ??
                null
              : null;

          return (
          <article className="disk" key={targetKey}>
            <header className="disk-header">
              <div>
                <h2>
                  {disk.imagePath
                    ? t("disk.headingImage")
                    : t("disk.heading", { index: disk.index })}{" "}
                  <span className="path">{disk.path}</span>
                  {disk.imagePath && (
                    <button
                      type="button"
                      className="small close-image"
                      onClick={() => closeImage(disk.imagePath as string)}
                      disabled={busy || applyingPlan}
                    >
                      {t("disk.closeImage")}
                    </button>
                  )}
                </h2>
                <p className="meta">
                  {formatSize(disk.sizeBytes)} · {disk.sectorSize} B/sector ·{" "}
                  {schemeLabel(disk.scheme, t)}
                  {disk.diskGuid && ` · ${disk.diskGuid}`}
                </p>
              </div>
              <div className="disk-actions">
                <span className="count">
                  {disk.partitions.length === 1
                    ? t("disk.partitionCountOne", { count: disk.partitions.length })
                    : t("disk.partitionCountMany", { count: disk.partitions.length })}
                </span>
                <div className="button-group">
                  <button
                    type="button"
                    className="small primary"
                    onClick={() => openDialog({ kind: "create", disk })}
                    disabled={busy || applyingPlan}
                  >
                    {t("disk.createPartition")}
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "format", disk, scheme: "gpt" })}
                    disabled={busy || hasQueue || applyingPlan}
                  >
                    {t("disk.formatGpt")}
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "format", disk, scheme: "mbr" })}
                    disabled={busy || hasQueue || applyingPlan}
                  >
                    {t("disk.formatMbr")}
                  </button>
                  {(disk.scheme === "gpt" || disk.scheme === "mbr") && (
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({
                          kind: "convert",
                          disk,
                          scheme: disk.scheme === "gpt" ? "mbr" : "gpt",
                        })
                      }
                      disabled={busy || hasQueue || applyingPlan}
                    >
                      {disk.scheme === "gpt" ? t("disk.convertToMbr") : t("disk.convertToGpt")}
                    </button>
                  )}
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "clone-disk", disk })}
                    disabled={busy || hasQueue || applyingPlan}
                  >
                    {t("disk.cloneDisk")}
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "backup", disk, partition: null })}
                    disabled={busy || applyingPlan}
                  >
                    {t("disk.backupDisk")}
                  </button>
                  {!disk.imagePath && (
                    <button
                      type="button"
                      className="small"
                      onClick={() => openDialog({ kind: "repair-boot", disk })}
                      disabled={busy || hasQueue || applyingPlan}
                    >
                      {t("disk.repairBoot")}
                    </button>
                  )}
                </div>
              </div>
            </header>

            {hasQueue && (
              <div className="queue-panel">
                <div className="queue-header">
                  <strong>{t("queue.title", { count: diskQueue.length })}</strong>
                  <button
                    type="button"
                    className="small"
                    onClick={() => discardQueue(targetKey)}
                    disabled={busy || applyingPlan}
                  >
                    {t("queue.discard")}
                  </button>
                </div>
                <ol className="queue-list">
                  {diskQueue.map((item) => (
                    <li key={item.id}>
                      <span>{item.label}</span>
                      <button
                        type="button"
                        className="small"
                        onClick={() => removeQueued(item.id)}
                        disabled={busy || applyingPlan}
                      >
                        {t("common.remove")}
                      </button>
                    </li>
                  ))}
                </ol>
                <div className="queue-actions">
                  <button
                    type="button"
                    className="small primary"
                    onClick={() => void applyQueued(disk)}
                    disabled={busy || applyingPlan}
                  >
                    {applyingPlan
                      ? t("queue.applying")
                      : t("queue.applyAll", { count: diskQueue.length })}
                  </button>
                </div>
                <p className="hint">{t("queue.hint")}</p>
              </div>
            )}

            {applyError && diskQueue.length > 0 && (
              <div className="error" role="alert">
                {applyError}
              </div>
            )}

            <DiskBar
              disk={disk}
              selectedNumber={selectedPartition ? selectedPartition.number : null}
              pendingMoves={pendingMoves}
              disabled={busy || applyingPlan}
              t={t}
              onSelect={(partitionNumber) =>
                setSelection({ targetKey, partitionNumber })
              }
              onMove={(partitionNumber, deltaBytes) => {
                const partition = disk.partitions.find(
                  (candidate) => candidate.number === partitionNumber,
                );
                if (!partition || deltaBytes === 0) {
                  return;
                }
                enqueueOperation(
                  disk,
                  { kind: "move", partitionNumber, deltaBytes },
                  t("queue.moveLabel", {
                    number: partitionNumber,
                    delta: formatSigned(deltaBytes),
                  }),
                );
              }}
            />
            <p className="hint disk-bar-hint">{t("disk.barHint")}</p>

            <div className="partition-panel">
              {selectedPartition ? (
                <>
                  <div className="partition-summary">
                    <div>
                      <h3>
                        {t("partition.title", { number: selectedPartition.number })}
                        {selectedPartition.name ? ` · ${selectedPartition.name}` : ""}
                      </h3>
                      <p className="meta">
                        {t("partition.type")}:{" "}
                        {selectedPartition.typeName ?? selectedPartition.typeId}
                        {selectedPartition.typeName ? ` (${selectedPartition.typeId})` : ""} ·{" "}
                        {t("partition.start")}: {formatSize(selectedPartition.offsetBytes)} ·{" "}
                        {t("partition.size")}: {formatSize(selectedPartition.sizeBytes)} ·{" "}
                        {t("partition.end")}:{" "}
                        {formatSize(selectedPartition.offsetBytes + selectedPartition.sizeBytes)}
                      </p>
                    </div>
                    <div className="partition-badges">
                      {selectedPartition.active && (
                        <span className="badge badge-boot">{t("partition.active")}</span>
                      )}
                      {isBootPartition(selectedPartition) && !selectedPartition.active && (
                        <span className="badge badge-boot">{t("partition.boot")}</span>
                      )}
                      {selectedPartition.hidden && (
                        <span className="badge">{t("partition.hidden")}</span>
                      )}
                    </div>
                  </div>
                  <div className="button-group partition-actions">
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "clone", disk, partition: selectedPartition })
                      }
                      disabled={
                        busy ||
                        applyingPlan ||
                        hasQueue ||
                        isExtendedPartition(selectedPartition)
                      }
                    >
                      {t("action.clone")}
                    </button>
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "backup", disk, partition: selectedPartition })
                      }
                      disabled={busy || applyingPlan || isExtendedPartition(selectedPartition)}
                    >
                      {t("action.backup")}
                    </button>
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "edit", disk, partition: selectedPartition })
                      }
                      disabled={busy || applyingPlan || isExtendedPartition(selectedPartition)}
                    >
                      {t("action.edit")}
                    </button>
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "resize", disk, partition: selectedPartition })
                      }
                      disabled={
                        busy ||
                        applyingPlan ||
                        hasQueue ||
                        isExtendedPartition(selectedPartition)
                      }
                    >
                      {t("action.resize")}
                    </button>
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "move", disk, partition: selectedPartition })
                      }
                      disabled={busy || applyingPlan || isExtendedPartition(selectedPartition)}
                    >
                      {t("action.move")}
                    </button>
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "letter", disk, partition: selectedPartition })
                      }
                      disabled={
                        busy ||
                        applyingPlan ||
                        hasQueue ||
                        Boolean(disk.imagePath) ||
                        isExtendedPartition(selectedPartition)
                      }
                    >
                      {t("action.letter")}
                    </button>
                    <button
                      type="button"
                      className="small"
                      onClick={() =>
                        openDialog({ kind: "label", disk, partition: selectedPartition })
                      }
                      disabled={
                        busy ||
                        applyingPlan ||
                        hasQueue ||
                        Boolean(disk.imagePath) ||
                        isExtendedPartition(selectedPartition)
                      }
                    >
                      {t("action.label")}
                    </button>
                    <button
                      type="button"
                      className="small danger"
                      onClick={() =>
                        openDialog({ kind: "format-fs", disk, partition: selectedPartition })
                      }
                      disabled={
                        busy ||
                        applyingPlan ||
                        hasQueue ||
                        Boolean(disk.imagePath) ||
                        isExtendedPartition(selectedPartition)
                      }
                    >
                      {t("action.formatFs")}
                    </button>
                    <button
                      type="button"
                      className="small danger"
                      onClick={() =>
                        openDialog({ kind: "delete", disk, partition: selectedPartition })
                      }
                      disabled={busy || applyingPlan}
                    >
                      {t("action.delete")}
                    </button>
                  </div>
                </>
              ) : (
                <p className="hint">{t("partition.selectPrompt")}</p>
              )}
            </div>
          </article>
          );
        })}
      </section>

      {applyingPlan && (
        <div
          className="modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-labelledby="plan-progress-title"
        >
          <div className="modal">
            <header className="modal-header">
              <h2 id="plan-progress-title">{t("plan.title")}</h2>
            </header>
            <div className="modal-body">
              {planProgress ? (
                <>
                  <p className="plan-status">
                    {t("plan.operation", {
                      index: planProgress.operationIndex + 1,
                      count: planProgress.operationCount,
                      kind: planProgress.kind,
                      phase: planProgress.phase,
                    })}
                  </p>
                  <progress
                    className="plan-progress"
                    max={
                      planProgress.phase === "copy" && planProgress.totalBytes > 0
                        ? planProgress.totalBytes
                        : 100
                    }
                    value={
                      planProgress.phase === "copy" && planProgress.totalBytes > 0
                        ? planProgress.completedBytes
                        : planProgress.phase === "done"
                          ? 100
                          : Math.round(
                              ((planProgress.operationIndex +
                                (planProgress.phase === "done" ? 1 : 0)) /
                                Math.max(planProgress.operationCount, 1)) *
                                100,
                            )
                    }
                  />
                  {planProgress.phase === "copy" && planProgress.totalBytes > 0 && (
                    <p className="hint">
                      {t("plan.movingData", {
                        done: formatSize(planProgress.completedBytes),
                        total: formatSize(planProgress.totalBytes),
                      })}
                    </p>
                  )}
                </>
              ) : (
                <p>{t("plan.preparing")}</p>
              )}
              <p className="hint">{t("plan.hint")}</p>
            </div>
            <footer className="modal-footer">
              <button type="button" className="danger" onClick={() => void cancelPlan()}>
                {t("plan.cancel")}
              </button>
            </footer>
          </div>
        </div>
      )}

      {dialog && (
        <div
          className="modal-backdrop"
          onMouseDown={(event) => {
            if (event.target === event.currentTarget) {
              closeDialog();
            }
          }}
        >
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-labelledby="operation-dialog-title"
          >
            <header className="modal-header">
              <h2 id="operation-dialog-title">{operations}</h2>
              <button
                type="button"
                className="icon-button"
                onClick={closeDialog}
                disabled={busy}
                aria-label={t("common.close")}
              >
                ×
              </button>
            </header>

            <div className="modal-body">
              {busy && operationProgress && (
                <div className="operation-progress" role="status" aria-live="polite">
                  <p className="plan-status">
                    {progressPhaseLabel(operationProgress.phase, t)}
                  </p>
                  <progress
                    className="plan-progress"
                    max={
                      operationProgress.totalBytes > 0
                        ? operationProgress.totalBytes
                        : undefined
                    }
                    value={
                      operationProgress.totalBytes > 0
                        ? Math.min(
                            operationProgress.completedBytes,
                            operationProgress.totalBytes,
                          )
                        : undefined
                    }
                  />
                  {operationProgress.phase !== "done" &&
                    operationProgress.totalBytes > 0 && (
                      <p className="hint">
                        {t("progress.bytes", {
                          done: formatSize(operationProgress.completedBytes),
                          total: formatSize(operationProgress.totalBytes),
                        })}
                      </p>
                    )}
                </div>
              )}
              {(dialog.kind === "create" ||
                dialog.kind === "delete" ||
                dialog.kind === "edit" ||
                dialog.kind === "move") && (
                <p className="hint">{t("dialog.queuedHint")}</p>
              )}

              {dialog.kind === "clone" && (
                <>
                  <p className="hint">
                    {t("clone.intro", {
                      number: dialog.partition.number,
                      type: dialog.partition.typeName ?? dialog.partition.typeId,
                      size: formatSize(dialog.partition.sizeBytes),
                    })}
                  </p>
                  <div className="field">
                    <label htmlFor="clone-dest">{t("field.destination")}</label>
                    <select
                      id="clone-dest"
                      value={cloneDestKey}
                      onChange={(event) => setCloneDestKey(event.currentTarget.value)}
                      disabled={busy}
                    >
                      {allTargets.map((target) => (
                        <option key={diskKey(target)} value={diskKey(target)}>
                          {diskLabel(target, t)} ({formatSize(target.sizeBytes)})
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="field">
                    <label htmlFor="clone-dest-partition">
                      {t("field.existingDestPartition")}
                    </label>
                    <input
                      id="clone-dest-partition"
                      type="text"
                      value={cloneDestPartition}
                      onChange={(event) => setCloneDestPartition(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.newPartition")}
                    />
                    <p className="hint">{t("clone.destHint")}</p>
                  </div>
                  <div className="field">
                    <label htmlFor="clone-name">{t("field.newPartitionName")}</label>
                    <input
                      id="clone-name"
                      type="text"
                      maxLength={36}
                      value={cloneName}
                      onChange={(event) => setCloneName(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.copy")}
                    />
                  </div>
                  <div className="warning-box">{t("clone.warning")}</div>
                </>
              )}

              {dialog.kind === "clone-disk" && (
                <>
                  <p className="hint">
                    {t("cloneDisk.intro", {
                      target: diskLabel(dialog.disk, t),
                      size: formatSize(dialog.disk.sizeBytes),
                      count:
                        dialog.disk.partitions.length === 1
                          ? t("cloneDisk.partitionCountOne", {
                              count: dialog.disk.partitions.length,
                            })
                          : t("cloneDisk.partitionCountMany", {
                              count: dialog.disk.partitions.length,
                            }),
                    })}
                  </p>
                  <div className="field">
                    <label htmlFor="clone-disk-dest">{t("field.destination")}</label>
                    <select
                      id="clone-disk-dest"
                      value={cloneDestKey}
                      onChange={(event) => setCloneDestKey(event.currentTarget.value)}
                      disabled={busy}
                    >
                      {allTargets
                        .filter((target) => diskKey(target) !== diskKey(dialog.disk))
                        .map((target) => (
                          <option key={diskKey(target)} value={diskKey(target)}>
                            {diskLabel(target, t)} ({formatSize(target.sizeBytes)})
                          </option>
                        ))}
                    </select>
                  </div>
                  {cloneDiskPreviewError && (
                    <div className="error" role="alert">
                      {cloneDiskPreviewError}
                    </div>
                  )}
                  {cloneDiskPreview &&
                    cloneDiskPreview.sourceSizeBytes !== cloneDiskPreview.destSizeBytes &&
                    cloneDiskPreview.layout.length > 0 && (
                      <div className="clone-resize-panel">
                        <label className="checkbox-field">
                          <input
                            type="checkbox"
                            checked={cloneResizeEnabled}
                            onChange={(event) =>
                              setCloneResizeEnabled(event.currentTarget.checked)
                            }
                            disabled={busy}
                          />
                          {t("cloneDisk.resizePartitions")}
                        </label>
                        {cloneResizeEnabled && (
                          <>
                            <p className="hint">
                              {cloneDiskPreview.resizeBytes > 0
                                ? t("cloneDisk.resizeExpand", {
                                    amount: formatSize(cloneDiskPreview.resizeBytes),
                                  })
                                : cloneDiskPreview.resizeBytes < 0
                                  ? t("cloneDisk.resizeShrink", {
                                      amount: formatSize(Math.abs(cloneDiskPreview.resizeBytes)),
                                    })
                                  : t("cloneDisk.resizeNone")}
                            </p>
                            {cloneResizableLayout.length === 0 ? (
                              <p className="hint">{t("cloneDisk.noResizable")}</p>
                            ) : (
                              <div className="clone-resize-list">
                                {cloneResizableLayout.map((partition) => {
                                  const weight =
                                    cloneResizeShares[partition.partitionNumber] ?? 0;
                                  const percent =
                                    cloneShareTotal > 0
                                      ? Math.round((weight / cloneShareTotal) * 1000) / 10
                                      : 0;
                                  const label =
                                    partition.name ??
                                    partition.typeName ??
                                    t("partition.title", {
                                      number: partition.partitionNumber,
                                    });
                                  return (
                                    <div
                                      className="clone-resize-row"
                                      key={partition.partitionNumber}
                                    >
                                      <div className="clone-resize-info">
                                        <strong>
                                          #{partition.partitionNumber} · {label}
                                        </strong>
                                        <span className="meta">
                                          {t("cloneDisk.currentSize", {
                                            size: formatSize(partition.sourceSizeBytes),
                                          })}
                                        </span>
                                      </div>
                                      <div className="clone-resize-share">
                                        <label
                                          htmlFor={`clone-share-${partition.partitionNumber}`}
                                        >
                                          {t("cloneDisk.sharePercent")}
                                        </label>
                                        <input
                                          id={`clone-share-${partition.partitionNumber}`}
                                          type="number"
                                          min={0}
                                          max={100}
                                          step={1}
                                          value={weight}
                                          onChange={(event) =>
                                            updateCloneResizeShare(
                                              partition.partitionNumber,
                                              Number(event.currentTarget.value),
                                            )
                                          }
                                          disabled={
                                            busy || cloneResizableLayout.length <= 1
                                          }
                                        />
                                        <span>%</span>
                                      </div>
                                      <div className="clone-resize-target">
                                        <span>
                                          {t("cloneDisk.targetSize", {
                                            size: formatSize(partition.targetSizeBytes),
                                          })}
                                        </span>
                                        {partition.deltaBytes !== 0 && (
                                          <span
                                            className={
                                              partition.deltaBytes > 0
                                                ? "delta-positive"
                                                : "delta-negative"
                                            }
                                          >
                                            {" "}
                                            ({formatSigned(partition.deltaBytes)})
                                          </span>
                                        )}
                                        {cloneResizableLayout.length > 1 && (
                                          <span className="meta">
                                            {" "}
                                            · {percent.toLocaleString(locale)} %
                                          </span>
                                        )}
                                      </div>
                                    </div>
                                  );
                                })}
                                <p className="hint">{t("cloneDisk.resizeHint")}</p>
                              </div>
                            )}
                            {cloneResizeIssues.length > 0 && (
                              <div className="warning-box" role="alert">
                                {cloneResizeIssues.map(({ partition, message }) => (
                                  <div key={partition.partitionNumber}>{message}</div>
                                ))}
                              </div>
                            )}
                          </>
                        )}
                      </div>
                    )}
                  {isBootDisk(dialog.disk) && !clonePreserveIds && (
                    <div className="warning-box">{t("cloneDisk.bootWarning")}</div>
                  )}
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={clonePreserveIds}
                      onChange={(event) => {
                        setClonePreserveIds(event.currentTarget.checked);
                        if (event.currentTarget.checked) {
                          setCloneForceNewIds(false);
                        }
                      }}
                      disabled={busy}
                    />
                    {t("cloneDisk.preserveIds")}
                  </label>
                  {isBootDisk(dialog.disk) && !clonePreserveIds && (
                    <label className="checkbox-field">
                      <input
                        type="checkbox"
                        checked={cloneForceNewIds}
                        onChange={(event) => setCloneForceNewIds(event.currentTarget.checked)}
                        disabled={busy}
                      />
                      {t("cloneDisk.forceNewIds")}
                    </label>
                  )}
                  <div className="warning-box">{t("cloneDisk.warning")}</div>
                </>
              )}

              {dialog.kind === "backup" && (
                <>
                  <p className="hint">
                    {dialog.partition
                      ? t("backup.introPartition", {
                          number: dialog.partition.number,
                          size: formatSize(dialog.partition.sizeBytes),
                        })
                      : t("backup.introDisk", {
                          target: diskLabel(dialog.disk, t),
                          size: formatSize(dialog.disk.sizeBytes),
                        })}
                    {t("backup.introFormat")}
                  </p>
                  <div className="field">
                    <label htmlFor="backup-file">{t("field.backupFile")}</label>
                    <div className="button-group">
                      <input
                        id="backup-file"
                        type="text"
                        value={backupFile}
                        onChange={(event) => setBackupFile(event.currentTarget.value)}
                        disabled={busy}
                        placeholder={t("backup.filePlaceholder")}
                        style={{ flex: 1 }}
                      />
                      <button
                        type="button"
                        className="small"
                        onClick={() => {
                          void (async () => {
                            try {
                              const path = await invoke<string | null>("pick_backup_save_file");
                              if (path) {
                                setBackupFile(path);
                              }
                            } catch (err) {
                              setDialogError(String(err));
                            }
                          })();
                        }}
                        disabled={busy}
                      >
                        {t("backup.chooseFile")}
                      </button>
                    </div>
                  </div>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={backupCompress}
                      onChange={(event) => setBackupCompress(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    {t("backup.compress")}
                  </label>
                  <p className="hint">{t("backup.hint")}</p>
                </>
              )}

              {dialog.kind === "repair-boot" && (
                <>
                  <div className="warning-box">
                    {t("repairBoot.warning", { targetOf: diskLabelOf(dialog.disk, t) })}
                  </div>
                  <div className="field">
                    <label htmlFor="repair-boot-partition">
                      {t("field.windowsPartitionOptional")}
                    </label>
                    <input
                      id="repair-boot-partition"
                      type="text"
                      value={bcdWindowsPartition}
                      onChange={(event) => setBcdWindowsPartition(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.newPartition")}
                    />
                  </div>
                  <div className="field">
                    <label htmlFor="repair-boot-windows-dir">
                      {t("field.windowsDirOptional")}
                    </label>
                    <input
                      id="repair-boot-windows-dir"
                      type="text"
                      value={bcdWindowsDir}
                      onChange={(event) => setBcdWindowsDir(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.autoWindowsDir")}
                    />
                  </div>
                  <div className="field">
                    <label htmlFor="repair-boot-firmware">{t("field.firmware")}</label>
                    <select
                      id="repair-boot-firmware"
                      value={bcdFirmware}
                      onChange={(event) =>
                        setBcdFirmware(
                          event.currentTarget.value as "auto" | "uefi" | "bios" | "all",
                        )
                      }
                      disabled={busy}
                    >
                      <option value="auto">{t("firmware.auto")}</option>
                      <option value="uefi">UEFI</option>
                      <option value="bios">BIOS</option>
                      <option value="all">{t("firmware.all")}</option>
                    </select>
                  </div>
                  <p className="hint">{t("repairBoot.hint")}</p>
                </>
              )}

              {dialog.kind === "restore" && (
                <>
                  <div className="field">
                    <label htmlFor="restore-file">{t("field.restoreFile")}</label>
                    <div className="button-group">
                      <input
                        id="restore-file"
                        type="text"
                        value={restoreFile}
                        onChange={(event) => {
                          setRestoreFile(event.currentTarget.value);
                          setRestoreInfo(null);
                        }}
                        disabled={busy}
                        placeholder={t("backup.filePlaceholder")}
                        style={{ flex: 1 }}
                      />
                      <button
                        type="button"
                        className="small"
                        onClick={() => {
                          void (async () => {
                            try {
                              const path = await invoke<string | null>("pick_backup_file");
                              if (!path) {
                                return;
                              }
                              setRestoreFile(path);
                              const info = await invoke<BackupInfo>("inspect_backup_file", {
                                path,
                              });
                              setRestoreInfo(info);
                              if (info.kind === "disco") {
                                setRestoreDestPartition("");
                              }
                              setDialogError(null);
                            } catch (err) {
                              setRestoreInfo(null);
                              setDialogError(String(err));
                            }
                          })();
                        }}
                        disabled={busy}
                      >
                        {t("restore.chooseFile")}
                      </button>
                    </div>
                  </div>
                  {restoreInfo && (
                    <p className="hint">
                      {t("restore.content", {
                        kind:
                          restoreInfo.kind === "disco"
                            ? t("restore.contentDisk")
                            : t("restore.contentPartition", {
                                number: restoreInfo.sourcePartition,
                              }),
                        size: formatSize(restoreInfo.payloadBytes),
                        compression: restoreInfo.compressed
                          ? t("restore.compressed")
                          : t("restore.uncompressed"),
                        hash: restoreInfo.sha256.slice(0, 16),
                      })}
                    </p>
                  )}
                  <div className="field">
                    <label htmlFor="restore-dest">{t("field.destination")}</label>
                    <select
                      id="restore-dest"
                      value={restoreDestKey}
                      onChange={(event) => setRestoreDestKey(event.currentTarget.value)}
                      disabled={busy}
                    >
                      {allTargets.map((target) => (
                        <option key={diskKey(target)} value={diskKey(target)}>
                          {diskLabel(target, t)} ({formatSize(target.sizeBytes)})
                        </option>
                      ))}
                    </select>
                  </div>
                  {restoreInfo?.kind !== "disco" && (
                    <div className="field">
                      <label htmlFor="restore-dest-partition">
                        {t("field.existingDestPartition")}
                      </label>
                      <input
                        id="restore-dest-partition"
                        type="text"
                        value={restoreDestPartition}
                        onChange={(event) => setRestoreDestPartition(event.currentTarget.value)}
                        disabled={busy}
                        placeholder={t("placeholder.newPartition")}
                      />
                      <p className="hint">{t("restore.destPartitionHint")}</p>
                    </div>
                  )}
                  <p className="hint">{t("restore.diskHint")}</p>
                  <div className="warning-box">{t("restore.warning")}</div>
                </>
              )}

              {dialog.kind === "format" && (
                <div className="warning-box">
                  {t("format.warning", {
                    index: dialog.disk.index,
                    path: dialog.disk.path,
                    scheme: dialog.scheme.toUpperCase(),
                  })}
                </div>
              )}

              {dialog.kind === "convert" && (
                <div className="warning-box">
                  {t("convert.warning", {
                    index: dialog.disk.index,
                    path: dialog.disk.path,
                    from: dialog.disk.scheme.toUpperCase(),
                    to: dialog.scheme.toUpperCase(),
                  })}
                </div>
              )}

              {dialog.kind === "delete" && (
                <div className="warning-box">
                  {t("delete.warning", {
                    number: dialog.partition.number,
                    type: dialog.partition.typeName ?? dialog.partition.typeId,
                    size: formatSize(dialog.partition.sizeBytes),
                    index: dialog.disk.index,
                  })}
                </div>
              )}

              {dialog.kind === "create" && (
                <>
                  <div className="field">
                    <label htmlFor="size-input">{t("field.newPartitionSize")}</label>
                    <div className="size-input">
                      <input
                        id="size-input"
                        type="number"
                        min="0"
                        step="any"
                        value={sizeValue}
                        onChange={(event) => setSizeValue(event.currentTarget.value)}
                        disabled={busy}
                        autoFocus
                      />
                      <select
                        value={sizeUnit}
                        onChange={(event) =>
                          setSizeUnit(event.currentTarget.value as SizeUnit)
                        }
                        disabled={busy}
                        aria-label={t("unit.label")}
                      >
                        <option value="MiB">MiB</option>
                        <option value="GiB">GiB</option>
                      </select>
                    </div>
                  </div>
                  <div className="field">
                    <label htmlFor="name-input">{t("field.nameOptionalGpt")}</label>
                    <input
                      id="name-input"
                      type="text"
                      maxLength={36}
                      value={partitionName}
                      onChange={(event) => setPartitionName(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.data")}
                    />
                  </div>
                  <div className="field">
                    <label htmlFor="align-select">{t("field.alignment")}</label>
                    <select
                      id="align-select"
                      value={alignmentBytes}
                      onChange={(event) => setAlignmentBytes(Number(event.currentTarget.value))}
                      disabled={busy}
                    >
                      <option value={MIB}>{t("alignment.1mib")}</option>
                      <option value={4096}>4 KiB</option>
                      <option value={512}>512 B</option>
                    </select>
                  </div>
                  {dialog.disk.scheme === "gpt" && (
                    <div className="field">
                      <label htmlFor="create-gpt-type">{t("field.gptType")}</label>
                      <select
                        id="create-gpt-type"
                        value={createGptType}
                        onChange={(event) => setCreateGptType(event.currentTarget.value)}
                        disabled={busy}
                      >
                        {GPT_TYPES.map((type) => (
                          <option key={type.id} value={type.id}>
                            {t(type.labelKey)}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}
                  {dialog.disk.scheme === "mbr" && (
                    <>
                      <div className="field">
                        <label htmlFor="create-mbr-type">{t("field.mbrType")}</label>
                        <input
                          id="create-mbr-type"
                          type="text"
                          value={createMbrType}
                          onChange={(event) => setCreateMbrType(event.currentTarget.value)}
                          disabled={busy || createLogical}
                          placeholder="0x07"
                        />
                        <p className="hint">{t("create.mbrHint")}</p>
                      </div>
                      <label className="checkbox-field">
                        <input
                          type="checkbox"
                          checked={createLogical}
                          onChange={(event) => setCreateLogical(event.currentTarget.checked)}
                          disabled={busy}
                        />
                        {t("create.logical")}
                      </label>
                      <p className="hint">{t("create.logicalHint")}</p>
                    </>
                  )}
                  <p className="hint">{t("create.hint")}</p>
                </>
              )}

              {dialog.kind === "resize" && (
                <>
                  <ResizeBar
                    disk={dialog.disk}
                    partition={dialog.partition}
                    sizeBytes={resizeSelectedBytes}
                    disabled={busy}
                    t={t}
                    onChange={(nextBytes) => {
                      setResizeBytes(nextBytes);
                      const formatted = sizeInputFromBytes(nextBytes);
                      setSizeValue(formatted.value);
                      setSizeUnit(formatted.unit);
                    }}
                  />
                  <div className="field">
                    <label htmlFor="size-input">{t("field.newSize")}</label>
                    <div className="size-input">
                      <input
                        id="size-input"
                        type="number"
                        min="0"
                        step="any"
                        value={sizeValue}
                        onChange={(event) => {
                          const value = event.currentTarget.value;
                          setSizeValue(value);
                          const parsed = parseSizeInput(value, sizeUnit);
                          if (parsed !== null && resizeDialogBounds) {
                            setResizeBytes(
                              clamp(
                                parsed,
                                resizeDialogBounds.minBytes,
                                resizeDialogBounds.maxBytes,
                              ),
                            );
                          }
                        }}
                        disabled={busy}
                        autoFocus
                      />
                      <select
                        value={sizeUnit}
                        onChange={(event) => {
                          const unit = event.currentTarget.value as SizeUnit;
                          setSizeUnit(unit);
                          const parsed = parseSizeInput(sizeValue, unit);
                          if (parsed !== null && resizeDialogBounds) {
                            setResizeBytes(
                              clamp(
                                parsed,
                                resizeDialogBounds.minBytes,
                                resizeDialogBounds.maxBytes,
                              ),
                            );
                          }
                        }}
                        disabled={busy}
                        aria-label={t("unit.label")}
                      >
                        <option value="MiB">MiB</option>
                        <option value="GiB">GiB</option>
                      </select>
                    </div>
                    {dialog.disk.imagePath && (
                      <>
                        <label className="checkbox-field">
                          <input
                            type="checkbox"
                            checked={resizeTableOnly}
                            onChange={(event) => setResizeTableOnly(event.currentTarget.checked)}
                            disabled={busy}
                          />
                          {t("resize.tableOnly")}
                        </label>
                        <p className="hint">{t("resize.imageHint")}</p>
                      </>
                    )}
                    <p className="hint">
                      {t("resize.hint", {
                        size: formatSize(dialog.partition.sizeBytes),
                      })}
                    </p>
                  </div>
                </>
              )}

              {dialog.kind === "move" && (
                <>
                  <div className="field">
                    <label htmlFor="size-input">{t("field.offset")}</label>
                    <div className="size-input">
                      <input
                        id="size-input"
                        type="number"
                        min="0"
                        step="any"
                        value={sizeValue}
                        onChange={(event) => setSizeValue(event.currentTarget.value)}
                        disabled={busy}
                        autoFocus
                      />
                      <select
                        value={sizeUnit}
                        onChange={(event) =>
                          setSizeUnit(event.currentTarget.value as SizeUnit)
                        }
                        disabled={busy}
                        aria-label={t("unit.label")}
                      >
                        <option value="MiB">MiB</option>
                        <option value="GiB">GiB</option>
                      </select>
                    </div>
                  </div>
                  <div className="field">
                    <label htmlFor="direction-input">{t("field.direction")}</label>
                    <select
                      id="direction-input"
                      value={direction}
                      onChange={(event) =>
                        setDirection(event.currentTarget.value as "forward" | "backward")
                      }
                      disabled={busy}
                    >
                      <option value="forward">{t("direction.forward")}</option>
                      <option value="backward">{t("direction.backward")}</option>
                    </select>
                    <p className="hint">
                      {t("move.hint", {
                        offset: formatSize(
                          offsetAfterQueuedMoves(
                            queue,
                            diskKey(dialog.disk),
                            dialog.partition.number,
                            dialog.partition.offsetBytes,
                          ),
                        ),
                      })}
                    </p>
                  </div>
                </>
              )}

              {dialog.kind === "label" && (
                <>
                  <div className="field">
                    <label htmlFor="volume-label-input">{t("field.volumeLabel")}</label>
                    <input
                      id="volume-label-input"
                      type="text"
                      maxLength={32}
                      value={volumeLabelValue}
                      onChange={(event) => setVolumeLabelValue(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.data")}
                      autoFocus
                    />
                    <p className="hint">{t("label.hint")}</p>
                  </div>
                </>
              )}

              {dialog.kind === "letter" && (
                <>
                  <div className="field">
                    <label htmlFor="drive-letter-input">{t("field.driveLetter")}</label>
                    <input
                      id="drive-letter-input"
                      type="text"
                      maxLength={1}
                      value={driveLetterValue}
                      onChange={(event) => setDriveLetterValue(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("letter.placeholder")}
                      autoFocus
                    />
                    <p className="hint">{t("letter.hint")}</p>
                  </div>
                </>
              )}

              {dialog.kind === "format-fs" && (
                <>
                  <div className="warning-box">
                    {t("formatFs.warning", {
                      number: dialog.partition.number,
                      size: formatSize(dialog.partition.sizeBytes),
                      index: dialog.disk.index,
                    })}
                  </div>
                  <div className="field">
                    <label htmlFor="fs-select">{t("field.filesystem")}</label>
                    <select
                      id="fs-select"
                      value={fsName}
                      onChange={(event) => setFsName(event.currentTarget.value)}
                      disabled={busy}
                    >
                      <option value="ntfs">NTFS</option>
                      <option value="fat32">FAT32</option>
                      <option value="exfat">exFAT</option>
                    </select>
                  </div>
                  <div className="field">
                    <label htmlFor="fs-label">{t("field.fsLabel")}</label>
                    <input
                      id="fs-label"
                      type="text"
                      maxLength={32}
                      value={fsLabel}
                      onChange={(event) => setFsLabel(event.currentTarget.value)}
                      disabled={busy}
                      placeholder={t("placeholder.data")}
                    />
                  </div>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={fsQuick}
                      onChange={(event) => setFsQuick(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    {t("formatFs.quick")}
                  </label>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={fsForceDismount}
                      onChange={(event) => setFsForceDismount(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    {t("formatFs.forceDismount")}
                  </label>
                  <p className="hint">{t("formatFs.forceDismountHint")}</p>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={fsCloseHandles}
                      onChange={(event) => setFsCloseHandles(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    {t("formatFs.closeHandles")}
                  </label>
                  <p className="hint">{t("formatFs.closeHandlesHint")}</p>
                </>
              )}

              {dialog.kind === "edit" && (
                <>
                  {dialog.disk.scheme === "gpt" && (
                    <>
                      <div className="field">
                        <label htmlFor="edit-name">{t("field.name")}</label>
                        <input
                          id="edit-name"
                          type="text"
                          maxLength={36}
                          value={editName}
                          onChange={(event) => setEditName(event.currentTarget.value)}
                          disabled={busy}
                          autoFocus
                        />
                      </div>
                      <div className="field">
                        <label htmlFor="edit-type">{t("field.gptType")}</label>
                        <select
                          id="edit-type"
                          value={editGptType}
                          onChange={(event) => setEditGptType(event.currentTarget.value)}
                          disabled={busy}
                        >
                          {GPT_TYPES.map((type) => (
                            <option key={type.id} value={type.id}>
                              {t(type.labelKey)}
                            </option>
                          ))}
                          {!GPT_TYPES.some((type) => type.id === editGptType) && (
                            <option value={editGptType}>{editGptType}</option>
                          )}
                        </select>
                        <p className="hint">
                          {t("edit.currentType", { type: dialog.partition.typeId })}
                        </p>
                      </div>
                      <div className="field">
                        <label htmlFor="edit-attrs">{t("field.editAttributes")}</label>
                        <input
                          id="edit-attrs"
                          type="text"
                          value={editAttributes}
                          onChange={(event) => setEditAttributes(event.currentTarget.value)}
                          disabled={busy}
                        />
                        <p className="hint">{t("edit.attributesHint")}</p>
                      </div>
                    </>
                  )}
                  {dialog.disk.scheme === "mbr" && (
                    <>
                      <div className="field">
                        <label htmlFor="edit-mbr-type">{t("field.mbrType")}</label>
                        <input
                          id="edit-mbr-type"
                          type="text"
                          value={editMbrType}
                          onChange={(event) => setEditMbrType(event.currentTarget.value)}
                          disabled={busy}
                          autoFocus
                        />
                        <p className="hint">
                          {t("edit.mbrHint", { type: dialog.partition.typeId })}
                        </p>
                      </div>
                      {dialog.partition.number <= 4 ? (
                        <label className="checkbox-field">
                          <input
                            type="checkbox"
                            checked={editActive}
                            onChange={(event) => setEditActive(event.currentTarget.checked)}
                            disabled={busy}
                          />
                          {t("edit.active")}
                        </label>
                      ) : (
                        <p className="hint">{t("edit.logicalActiveHint")}</p>
                      )}
                    </>
                  )}
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={editHidden}
                      onChange={(event) => setEditHidden(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    {t("edit.hidden")}
                  </label>
                  <p className="hint">{t("edit.hiddenHint")}</p>
                </>
              )}

              {dialogError && (
                <div className="error" role="alert">
                  {dialogError}
                </div>
              )}
            </div>

            <footer className="modal-footer">
              <button type="button" onClick={closeDialog} disabled={busy}>
                {t("common.cancel")}
              </button>
              <button
                type="button"
                className={dangerDialog ? "danger" : "primary"}
                onClick={() => void execute()}
                disabled={
                  busy ||
                  (dialog.kind === "clone-disk" &&
                    cloneResizeEnabled &&
                    cloneResizeIssues.length > 0)
                }
              >
                {busy ? t("common.running") : confirmLabel(dialog, t)}
              </button>
            </footer>
          </div>
        </div>
      )}
    </main>
  );
}

export default App;
