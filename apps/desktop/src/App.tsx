import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./App.css";

type Partition = {
  number: number;
  offsetBytes: number;
  sizeBytes: number;
  typeId: string;
  typeName: string | null;
  name: string | null;
  uniqueId: string | null;
  attributes: string | null;
  active: boolean | null;
  hidden: boolean;
};

type Disk = {
  index: number;
  path: string;
  imagePath: string | null;
  sizeBytes: number;
  sectorSize: number;
  scheme: "gpt" | "mbr" | "unknown";
  diskGuid: string | null;
  diskSignature: number | null;
  partitions: Partition[];
};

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

function diskKey(disk: Disk): string {
  return disk.imagePath ? `image:${disk.imagePath}` : `disk:${disk.index}`;
}

function diskLabel(disk: Disk): string {
  return disk.imagePath ? `la imagen ${disk.imagePath}` : `el disco ${disk.index}`;
}

type PlanProgressEvent = {
  operationIndex: number;
  operationCount: number;
  kind: string;
  phase: string;
  completedBytes: number;
  totalBytes: number;
};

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
  | { kind: "restore" };

const GPT_TYPES = [
  { id: "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", label: "Datos básicos (Microsoft)" },
  { id: "C12A7328-F81F-11D2-BA4B-00A0C93EC93B", label: "EFI System Partition" },
  { id: "E3C9E316-0B5C-4DB8-817D-F92DF00215AE", label: "Microsoft Reserved" },
  { id: "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC", label: "Windows Recovery" },
  { id: "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3", label: "LDM Metadata" },
  { id: "AF9B60A0-1431-4F62-BC68-3311714A69AD", label: "LDM Data" },
  { id: "0FC63DAF-8483-4772-8E79-3D69D8477DE4", label: "Linux Filesystem" },
  { id: "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F", label: "Linux Swap" },
  { id: "21686148-6449-6E6F-744E-656564454649", label: "BIOS Boot Partition" },
];

const MIB = 1024 * 1024;
const GIB = 1024 * MIB;

function formatSize(bytes: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(2)} ${units[unit]}`;
}

function formatSigned(bytes: number): string {
  return bytes < 0 ? `-${formatSize(Math.abs(bytes))}` : `+${formatSize(bytes)}`;
}

function schemeLabel(scheme: Disk["scheme"]): string {
  switch (scheme) {
    case "gpt":
      return "GPT";
    case "mbr":
      return "MBR";
    default:
      return "Desconocido";
  }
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

function dialogTitle(dialog: DialogState): string {
  if (dialog.kind === "restore") {
    return "Restaurar backup";
  }
  const target = diskLabel(dialog.disk);
  switch (dialog.kind) {
    case "create":
      return `Crear partición en ${target}`;
    case "format":
      return `Formatear ${target} como ${dialog.scheme.toUpperCase()}`;
    case "convert":
      return `Convertir ${target} de ${dialog.disk.scheme.toUpperCase()} a ${dialog.scheme.toUpperCase()}`;
    case "delete":
      return `Eliminar partición ${dialog.partition.number} de ${target}`;
    case "resize":
      return `Redimensionar partición ${dialog.partition.number} de ${target}`;
    case "move":
      return `Mover partición ${dialog.partition.number} de ${target}`;
    case "edit":
      return `Editar partición ${dialog.partition.number} de ${target}`;
    case "format-fs":
      return `Formatear partición ${dialog.partition.number} de ${target}`;
    case "letter":
      return `Letra de unidad de la partición ${dialog.partition.number} de ${target}`;
    case "label":
      return `Etiqueta de volumen de la partición ${dialog.partition.number} de ${target}`;
    case "clone":
      return `Clonar partición ${dialog.partition.number} de ${target}`;
    case "clone-disk":
      return `Clonar ${target} como disco completo`;
    case "backup":
      return dialog.partition
        ? `Backup de la partición ${dialog.partition.number} de ${target}`
        : `Backup de ${target}`;
  }
}

function confirmLabel(dialog: DialogState): string {
  switch (dialog.kind) {
    case "create":
      return "Crear partición";
    case "format":
      return "Formatear";
    case "convert":
      return "Convertir";
    case "delete":
      return "Eliminar";
    case "resize":
      return "Redimensionar";
    case "move":
      return "Mover";
    case "edit":
      return "Guardar cambios";
    case "format-fs":
      return "Formatear";
    case "letter":
      return "Aplicar letra";
    case "label":
      return "Cambiar etiqueta";
    case "clone":
      return "Clonar partición";
    case "clone-disk":
      return "Clonar disco";
    case "backup":
      return "Crear backup";
    case "restore":
      return "Restaurar";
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
  const [images, setImages] = useState<Disk[]>([]);
  const imagePathsRef = useRef<string[]>([]);
  const [resizeTableOnly, setResizeTableOnly] = useState(false);
  const [cloneDestKey, setCloneDestKey] = useState("");
  const [cloneDestPartition, setCloneDestPartition] = useState("");
  const [cloneName, setCloneName] = useState("");
  const [clonePreserveIds, setClonePreserveIds] = useState(false);
  const [cloneForceNewIds, setCloneForceNewIds] = useState(false);
  const [backupFile, setBackupFile] = useState("");
  const [backupCompress, setBackupCompress] = useState(true);
  const [restoreFile, setRestoreFile] = useState("");
  const [restoreInfo, setRestoreInfo] = useState<BackupInfo | null>(null);
  const [restoreDestKey, setRestoreDestKey] = useState("");
  const [restoreDestPartition, setRestoreDestPartition] = useState("");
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
                  ? `Disco ${recovery.diskIndex}: no se pudo recuperar el journal (${recovery.error})`
                  : `Disco ${recovery.diskIndex}: journal recuperado (${recovery.restoredRecords} pasos restaurados)`,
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
  }, []);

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
      setRecoveryNotice(`Imagen abierta: ${path}.`);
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
      setDiagnosticNotice(`Diagnóstico exportado en ${written}.`);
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
    setSizeValue("1");
    setSizeUnit("GiB");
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
    setDialog(next);
  };

  const closeDialog = () => {
    if (!busy) {
      setDialog(null);
      setDialogError(null);
    }
  };

  const enqueueOperation = (
    disk: Disk,
    operation: PlanOperationDto,
    label: string,
  ) => {
    queueIdCounter += 1;
    setQueue((current) => [
      ...current,
      {
        id: queueIdCounter,
        targetKey: diskKey(disk),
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
        `${diskLabel(disk)}: plan aplicado (${pending.length} operación${pending.length === 1 ? "" : "es"}).`,
      );
      await refresh();
    } catch (err) {
      const message = String(err);
      if (message.includes("cancelada")) {
        setApplyError("Plan cancelado; los cambios y los datos fueron revertidos.");
      } else {
        setApplyError(`El plan falló y se revirtió completo: ${message}`);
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
          setDialogError("Ingresá un tamaño válido mayor que 0.");
          return;
        }
        let mbrType: number | null = null;
        let logical = false;
        if (dialog.disk.scheme === "mbr") {
          const parsedMbrType = parseMbrTypeInput(createMbrType);
          if (parsedMbrType === null) {
            setDialogError("Ingresá un tipo MBR válido (por ejemplo 0x07 o 0x0F).");
            return;
          }
          mbrType = parsedMbrType;
          logical = createLogical;
        }
        const name = partitionName.trim() || null;
        const extra = logical
          ? " (lógica)"
          : mbrType !== null && [0x05, 0x0f, 0x85].includes(mbrType)
            ? " (extendida)"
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
          `Crear partición de ${formatSize(bytes)}${name ? ` "${name}"` : ""}${extra}`,
        );
        return;
      }
      case "letter": {
        const trimmed = driveLetterValue.trim();
        if (trimmed !== "" && !/^[A-Za-z]$/.test(trimmed)) {
          setDialogError("Ingresá una sola letra A-Z o dejá vacío para quitar la letra.");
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
            setDialogError("Ingresá atributos GPT válidos (0x... o decimal).");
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
            `Editar partición ${dialog.partition.number}`,
          );
        } else if (dialog.disk.scheme === "mbr") {
          const mbrType = parseMbrTypeInput(editMbrType);
          if (mbrType === null) {
            setDialogError("Ingresá un tipo MBR válido (por ejemplo 0x07).");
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
            `Editar partición ${dialog.partition.number}`,
          );
        } else {
          setDialogError("Este disco no tiene un esquema de particiones editable.");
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
          setDialogError("Elegí un destino para el clonado.");
          return;
        }
        const rawPartition = cloneDestPartition.trim();
        let destPartition: number | null = null;
        if (rawPartition !== "") {
          if (!/^\d+$/.test(rawPartition) || Number(rawPartition) < 1) {
            setDialogError(
              "Ingresá un número de partición destino válido o dejalo vacío para crear una nueva.",
            );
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
          setDialogError("Elegí un destino para el clonado.");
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
        };
        break;
      }
      case "backup":
        if (backupFile.trim() === "") {
          setDialogError("Elegí un archivo de destino para el backup.");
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
      case "restore": {
        if (restoreFile.trim() === "") {
          setDialogError("Elegí un archivo de backup.");
          return;
        }
        const dest = allTargets.find((target) => diskKey(target) === restoreDestKey);
        if (!dest) {
          setDialogError("Elegí un destino para el restore.");
          return;
        }
        const rawPartition = restoreInfo?.kind === "disco" ? "" : restoreDestPartition.trim();
        let destPartition: number | null = null;
        if (rawPartition !== "") {
          if (!/^\d+$/.test(rawPartition) || Number(rawPartition) < 1) {
            setDialogError(
              "Ingresá un número de partición destino válido o dejalo vacío para crear una nueva.",
            );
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
          `Eliminar partición ${dialog.partition.number}`,
        );
        return;
      case "resize": {
        if (bytes === null) {
          setDialogError("Ingresá un tamaño nuevo válido mayor que 0.");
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
          setDialogError("Ingresá un desplazamiento válido mayor que 0.");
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
          `Mover partición ${dialog.partition.number} ${formatSigned(deltaBytes)}`,
        );
        return;
      }
    }

    setBusy(true);
    try {
      const result = await invoke<unknown>(command, args);
      if (dialog.kind === "format-fs" && Array.isArray(result) && result.length > 0) {
        setRecoveryNotice(`Formateo completado. Aplicaciones cerradas: ${result.join(", ")}.`);
      }
      if (dialog.kind === "convert" && result && typeof result === "object") {
        const conversion = result as ConversionResult;
        setRecoveryNotice(
          `${diskLabel(dialog.disk)} convertido de ${conversion.from.toUpperCase()} a ${conversion.to.toUpperCase()} (${conversion.partitions} particiones conservadas).`,
        );
      }
      if (dialog.kind === "clone" && result && typeof result === "object") {
        const clone = result as ClonePartitionResult;
        setRecoveryNotice(
          `Partición ${clone.sourcePartition} clonada en la partición ${clone.destPartition} (${formatSize(clone.bytesCopied)} copiados, SHA-256 ${clone.sha256.slice(0, 16)}…).`,
        );
      }
      if (dialog.kind === "clone-disk" && result && typeof result === "object") {
        const clone = result as CloneDiskResult;
        setRecoveryNotice(
          `Disco clonado: ${clone.partitionsCopied} particiones, ${formatSize(clone.bytesCopied)} copiados, SHA-256 ${clone.sha256.slice(0, 16)}….`,
        );
      }
      if (dialog.kind === "backup" && result && typeof result === "object") {
        const backup = result as BackupResult;
        setRecoveryNotice(
          `Backup creado en ${backupFile.trim()}: ${formatSize(backup.info.payloadBytes)} de datos, archivo ${formatSize(backup.archiveBytes)}, SHA-256 ${backup.info.sha256.slice(0, 16)}….`,
        );
      }
      if (dialog.kind === "restore" && result && typeof result === "object") {
        const restore = result as RestoreResult;
        setRecoveryNotice(
          restore.kind === "disco"
            ? `Backup de disco restaurado: ${formatSize(restore.bytesWritten)} escritos, SHA-256 ${restore.sha256.slice(0, 16)}….`
            : `Backup de partición restaurado en la partición ${restore.destPartition}${restore.newPartition ? " (nueva)" : ""}: ${formatSize(restore.bytesWritten)} escritos, SHA-256 ${restore.sha256.slice(0, 16)}….`,
        );
      }
      setDialog(null);
      await refresh();
    } catch (err) {
      setDialogError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const dangerDialog =
    dialog?.kind === "format" ||
    dialog?.kind === "delete" ||
    dialog?.kind === "convert" ||
    dialog?.kind === "clone" ||
    dialog?.kind === "clone-disk" ||
    dialog?.kind === "restore";
  const isExtendedPartition = (partition: Partition) =>
    ["0x05", "0x0F", "0x85"].includes(partition.typeId);

  return (
    <main className="app">
      <header className="app-header">
        <div>
          <h1>PartWin</h1>
          <p>
            Gestor de particiones para Windows
            {version ? ` · v${version}` : ""}
          </p>
        </div>
        <div className="button-group">
          <button
            type="button"
            onClick={() => void openImage()}
            disabled={busy || applyingPlan}
          >
            Abrir imagen...
          </button>
          <button
            type="button"
            onClick={() => openDialog({ kind: "restore" })}
            disabled={busy || applyingPlan}
          >
            Restaurar backup...
          </button>
          <button
            type="button"
            onClick={() => void exportDiagnostics()}
            disabled={busy || applyingPlan}
          >
            Diagnóstico...
          </button>
          <button
            type="button"
            onClick={() => void refresh()}
            disabled={loading || busy || applyingPlan}
          >
            {loading ? "Leyendo..." : "Actualizar"}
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
        <p className="empty">No se encontraron discos físicos.</p>
      )}

      <section className="disks">
        {[...disks, ...images].map((disk) => {
          const targetKey = diskKey(disk);
          const diskQueue = queue.filter((item) => item.targetKey === targetKey);
          const hasQueue = diskQueue.length > 0;
          return (
          <article className="disk" key={targetKey}>
            <header className="disk-header">
              <div>
                <h2>
                  {disk.imagePath ? "Imagen" : `Disco ${disk.index}`}{" "}
                  <span className="path">{disk.path}</span>
                  {disk.imagePath && (
                    <button
                      type="button"
                      className="small"
                      onClick={() => closeImage(disk.imagePath as string)}
                      disabled={busy || applyingPlan}
                      style={{ marginLeft: "8px" }}
                    >
                      Cerrar imagen
                    </button>
                  )}
                </h2>
                <p className="meta">
                  {formatSize(disk.sizeBytes)} · {disk.sectorSize} B/sector ·{" "}
                  {schemeLabel(disk.scheme)}
                  {disk.diskGuid && ` · ${disk.diskGuid}`}
                </p>
              </div>
              <div className="disk-actions">
                <span className="count">
                  {disk.partitions.length} partición{disk.partitions.length === 1 ? "" : "es"}
                </span>
                <div className="button-group">
                  <button
                    type="button"
                    className="small primary"
                    onClick={() => openDialog({ kind: "create", disk })}
                    disabled={busy || applyingPlan}
                  >
                    Crear partición
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "format", disk, scheme: "gpt" })}
                    disabled={busy || hasQueue || applyingPlan}
                  >
                    Formatear GPT
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "format", disk, scheme: "mbr" })}
                    disabled={busy || hasQueue || applyingPlan}
                  >
                    Formatear MBR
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
                      {disk.scheme === "gpt" ? "Convertir a MBR" : "Convertir a GPT"}
                    </button>
                  )}
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "clone-disk", disk })}
                    disabled={busy || hasQueue || applyingPlan}
                  >
                    Clonar disco...
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "backup", disk, partition: null })}
                    disabled={busy || applyingPlan}
                  >
                    Backup disco...
                  </button>
                </div>
              </div>
            </header>

            {hasQueue && (
              <div className="queue-panel">
                <div className="queue-header">
                  <strong>Cola de cambios pendientes ({diskQueue.length})</strong>
                  <button
                    type="button"
                    className="small"
                    onClick={() => discardQueue(targetKey)}
                    disabled={busy || applyingPlan}
                  >
                    Descartar cola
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
                        Quitar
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
                    {applyingPlan ? "Aplicando..." : `Aplicar todo (${diskQueue.length})`}
                  </button>
                </div>
                <p className="hint">
                  Las operaciones se ejecutan en orden dentro de una sola transacción; si una
                  falla o se cancela, se revierte la tabla y también los datos sobrescritos por
                  movimientos. Mientras haya una cola pendiente, las acciones de sistema de
                  archivos, formato, conversión, letra y etiqueta quedan deshabilitadas.
                </p>
              </div>
            )}

            {applyError && diskQueue.length > 0 && (
              <div className="error" role="alert">
                {applyError}
              </div>
            )}

            {disk.partitions.length === 0 ? (
              <p className="empty">Sin particiones detectadas.</p>
            ) : (
              <div className="table-wrap">
                <table>
                  <thead>
                    <tr>
                      <th>#</th>
                      <th>Tipo</th>
                      <th>Nombre</th>
                      <th>Inicio</th>
                      <th>Tamaño</th>
                      <th>Acciones</th>
                    </tr>
                  </thead>
                  <tbody>
                    {disk.partitions.map((partition) => (
                      <tr key={partition.number}>
                        <td>{partition.number}</td>
                        <td>
                          <div>{partition.typeName ?? partition.typeId}</div>
                          {partition.typeName && (
                            <div className="type-id">{partition.typeId}</div>
                          )}
                        </td>
                        <td>{partition.name ?? "—"}</td>
                        <td>{formatSize(partition.offsetBytes)}</td>
                        <td>{formatSize(partition.sizeBytes)}</td>
                        <td>
                          <div className="button-group">
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "clone", disk, partition })}
                              disabled={
                                busy ||
                                applyingPlan ||
                                hasQueue ||
                                isExtendedPartition(partition)
                              }
                            >
                              Clonar
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "backup", disk, partition })}
                              disabled={
                                busy ||
                                applyingPlan ||
                                isExtendedPartition(partition)
                              }
                            >
                              Backup
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "edit", disk, partition })}
                              disabled={busy || applyingPlan || isExtendedPartition(partition)}
                            >
                              Editar
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "resize", disk, partition })}
                              disabled={
                                busy ||
                                applyingPlan ||
                                hasQueue ||
                                isExtendedPartition(partition)
                              }
                            >
                              Redimensionar
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "move", disk, partition })}
                              disabled={busy || applyingPlan || isExtendedPartition(partition)}
                            >
                              Mover
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "letter", disk, partition })}
                              disabled={
                                busy ||
                                applyingPlan ||
                                hasQueue ||
                                Boolean(disk.imagePath) ||
                                isExtendedPartition(partition)
                              }
                            >
                              Letra
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "label", disk, partition })}
                              disabled={
                                busy ||
                                applyingPlan ||
                                hasQueue ||
                                Boolean(disk.imagePath) ||
                                isExtendedPartition(partition)
                              }
                            >
                              Etiqueta
                            </button>
                            <button
                              type="button"
                              className="small danger"
                              onClick={() => openDialog({ kind: "format-fs", disk, partition })}
                              disabled={
                                busy ||
                                applyingPlan ||
                                hasQueue ||
                                Boolean(disk.imagePath) ||
                                isExtendedPartition(partition)
                              }
                            >
                              Formatear FS
                            </button>
                            <button
                              type="button"
                              className="small danger"
                              onClick={() => openDialog({ kind: "delete", disk, partition })}
                              disabled={busy || applyingPlan}
                            >
                              Eliminar
                            </button>
                          </div>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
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
              <h2 id="plan-progress-title">Aplicando plan de cambios</h2>
            </header>
            <div className="modal-body">
              {planProgress ? (
                <>
                  <p className="plan-status">
                    Operación {planProgress.operationIndex + 1} de {planProgress.operationCount}:{" "}
                    {planProgress.kind} ({planProgress.phase})
                  </p>
                  <progress
                    className="plan-progress"
                    max={planProgress.phase === "copy" && planProgress.totalBytes > 0 ? planProgress.totalBytes : 100}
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
                      Moviendo datos: {formatSize(planProgress.completedBytes)} /{" "}
                      {formatSize(planProgress.totalBytes)}
                    </p>
                  )}
                </>
              ) : (
                <p>Preparando el plan...</p>
              )}
              <p className="hint">
                Si cancelás, la transacción se revierte y se restauran los datos sobrescritos por
                movimientos. Las operaciones rápidas pueden terminar antes de procesar la
                cancelación.
              </p>
            </div>
            <footer className="modal-footer">
              <button type="button" className="danger" onClick={() => void cancelPlan()}>
                Cancelar plan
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
              <h2 id="operation-dialog-title">{dialogTitle(dialog)}</h2>
              <button
                type="button"
                className="icon-button"
                onClick={closeDialog}
                disabled={busy}
                aria-label="Cerrar"
              >
                ×
              </button>
            </header>

            <div className="modal-body">
              {(dialog.kind === "create" ||
                dialog.kind === "delete" ||
                dialog.kind === "edit" ||
                dialog.kind === "move") && (
                <p className="hint">
                  Esta operación se agrega a la cola del disco; se aplicará al pulsar "Aplicar
                  todo" en la tarjeta del disco.
                </p>
              )}

              {dialog.kind === "clone" && (
                <>
                  <p className="hint">
                    Se copiará la partición {dialog.partition.number} (
                    {dialog.partition.typeName ?? dialog.partition.typeId},{" "}
                    {formatSize(dialog.partition.sizeBytes)}) sector a sector, con verificación
                    SHA-256. La partición nueva conserva tipo, atributos y nombre; en GPT recibe un
                    GUID único nuevo.
                  </p>
                  <div className="field">
                    <label htmlFor="clone-dest">Destino</label>
                    <select
                      id="clone-dest"
                      value={cloneDestKey}
                      onChange={(event) => setCloneDestKey(event.currentTarget.value)}
                      disabled={busy}
                    >
                      {allTargets.map((target) => (
                        <option key={diskKey(target)} value={diskKey(target)}>
                          {diskLabel(target)} ({formatSize(target.sizeBytes)})
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="field">
                    <label htmlFor="clone-dest-partition">
                      Partición destino existente (vacío = crear nueva)
                    </label>
                    <input
                      id="clone-dest-partition"
                      type="text"
                      value={cloneDestPartition}
                      onChange={(event) => setCloneDestPartition(event.currentTarget.value)}
                      disabled={busy}
                      placeholder="Nueva partición"
                    />
                    <p className="hint">
                      Si se indica una partición existente se sobrescribe su contenido (debe ser
                      igual o más grande que el origen). Si se deja vacío se crea una partición
                      nueva del mismo tamaño en el primer hueco libre.
                    </p>
                  </div>
                  <div className="field">
                    <label htmlFor="clone-name">Nombre de la nueva partición (opcional, GPT)</label>
                    <input
                      id="clone-name"
                      type="text"
                      maxLength={36}
                      value={cloneName}
                      onChange={(event) => setCloneName(event.currentTarget.value)}
                      disabled={busy}
                      placeholder="Copia"
                    />
                  </div>
                  <div className="warning-box">
                    <strong>Atención:</strong> si se sobrescribe una partición destino, sus datos
                    actuales se pierden. Si se crea una partición nueva, se modifica la tabla del
                    destino. Esta acción no se puede deshacer.
                  </div>
                </>
              )}

              {dialog.kind === "clone-disk" && (
                <>
                  <p className="hint">
                    Se copiarán la tabla y todas las particiones de {diskLabel(dialog.disk)} (
                    {formatSize(dialog.disk.sizeBytes)}, {dialog.disk.partitions.length} partición
                    {dialog.disk.partitions.length === 1 ? "" : "es"}) con verificación SHA-256. El
                    destino puede ser más grande o más chico si todas las particiones entran.
                  </p>
                  <div className="field">
                    <label htmlFor="clone-disk-dest">Destino</label>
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
                            {diskLabel(target)} ({formatSize(target.sizeBytes)})
                          </option>
                        ))}
                    </select>
                  </div>
                  {isBootDisk(dialog.disk) && !clonePreserveIds && (
                    <div className="warning-box">
                      <strong>Atención:</strong> el disco origen contiene una partición de arranque
                      (ESP o activa). Con identificadores nuevos puede requerir reparar el BCD con
                      herramientas de Windows; se recomienda conservar los identificadores.
                    </div>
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
                    Conservar firmas e identificadores del origen (recomendado para discos de
                    arranque)
                  </label>
                  {isBootDisk(dialog.disk) && !clonePreserveIds && (
                    <label className="checkbox-field">
                      <input
                        type="checkbox"
                        checked={cloneForceNewIds}
                        onChange={(event) => setCloneForceNewIds(event.currentTarget.checked)}
                        disabled={busy}
                      />
                      Forzar identificadores nuevos asumiendo que habrá que reparar el BCD
                    </label>
                  )}
                  <div className="warning-box">
                    <strong>Atención:</strong> se reescribirán la tabla y las particiones del destino.
                    Sus datos actuales quedarán inaccesibles o se perderán. Esta acción no se puede
                    deshacer.
                  </div>
                </>
              )}

              {dialog.kind === "backup" && (
                <>
                  <p className="hint">
                    Se creará un backup{" "}
                    {dialog.partition
                      ? `de la partición ${dialog.partition.number} (${formatSize(dialog.partition.sizeBytes)})`
                      : `del disco completo ${diskLabel(dialog.disk)} (${formatSize(dialog.disk.sizeBytes)})`}{" "}
                    en formato .pwb con verificación SHA-256.
                  </p>
                  <div className="field">
                    <label htmlFor="backup-file">Archivo de destino</label>
                    <div className="button-group">
                      <input
                        id="backup-file"
                        type="text"
                        value={backupFile}
                        onChange={(event) => setBackupFile(event.currentTarget.value)}
                        disabled={busy}
                        placeholder="C:\Backups\disco.pwb"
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
                        Elegir archivo...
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
                    Comprimir chunks (deflate)
                  </label>
                  <p className="hint">
                    En discos físicos con volúmenes montados, PartWin los bloquea y desmonta durante
                    la lectura para obtener una copia consistente; el disco del sistema no se puede
                    leer de esta forma.
                  </p>
                </>
              )}

              {dialog.kind === "restore" && (
                <>
                  <div className="field">
                    <label htmlFor="restore-file">Archivo de backup</label>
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
                        placeholder="C:\Backups\disco.pwb"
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
                        Elegir backup...
                      </button>
                    </div>
                  </div>
                  {restoreInfo && (
                    <p className="hint">
                      Contenido:{" "}
                      {restoreInfo.kind === "disco"
                        ? "disco completo"
                        : `partición ${restoreInfo.sourcePartition}`}{" "}
                      · {formatSize(restoreInfo.payloadBytes)} ·{" "}
                      {restoreInfo.compressed ? "comprimido" : "sin compresión"} · SHA-256{" "}
                      {restoreInfo.sha256.slice(0, 16)}…
                    </p>
                  )}
                  <div className="field">
                    <label htmlFor="restore-dest">Destino</label>
                    <select
                      id="restore-dest"
                      value={restoreDestKey}
                      onChange={(event) => setRestoreDestKey(event.currentTarget.value)}
                      disabled={busy}
                    >
                      {allTargets.map((target) => (
                        <option key={diskKey(target)} value={diskKey(target)}>
                          {diskLabel(target)} ({formatSize(target.sizeBytes)})
                        </option>
                      ))}
                    </select>
                  </div>
                  {restoreInfo?.kind !== "disco" && (
                    <div className="field">
                      <label htmlFor="restore-dest-partition">
                        Partición destino existente (vacío = crear nueva)
                      </label>
                      <input
                        id="restore-dest-partition"
                        type="text"
                        value={restoreDestPartition}
                        onChange={(event) => setRestoreDestPartition(event.currentTarget.value)}
                        disabled={busy}
                        placeholder="Nueva partición"
                      />
                      <p className="hint">
                        Si se deja vacío, un backup de partición crea una partición nueva con el
                        tipo y nombre guardados. Si se indica una partición existente de igual o
                        mayor tamaño, se sobrescribe su contenido.
                      </p>
                    </div>
                  )}
                  <p className="hint">
                    Un backup de disco puede restaurarse en un destino más chico si todas sus
                    particiones entran; en ese caso se copian la tabla y las particiones y se
                    descarta la cola no particionada.
                  </p>
                  <div className="warning-box">
                    <strong>Atención:</strong> el contenido del destino se sobrescribe. Si se
                    restaura un backup de disco, se reemplaza la tabla de particiones y todos los
                    datos del destino. Esta acción no se puede deshacer.
                  </div>
                </>
              )}

              {dialog.kind === "format" && (
                <div className="warning-box">
                  <strong>Atención:</strong> se reescribirá la tabla de particiones del disco{" "}
                  {dialog.disk.index} ({dialog.disk.path}) como{" "}
                  {dialog.scheme.toUpperCase()}. Las particiones existentes y sus datos quedarán
                  inaccesibles o se perderán. Esta acción requiere permisos de administrador y no
                  se puede deshacer.
                </div>
              )}

              {dialog.kind === "convert" && (
                <div className="warning-box">
                  <strong>Atención:</strong> se reescribirá solo la tabla de particiones del disco{" "}
                  {dialog.disk.index} ({dialog.disk.path}) para convertirla de{" "}
                  {dialog.disk.scheme.toUpperCase()} a {dialog.scheme.toUpperCase()}. Las
                  particiones y sus datos se conservan en el mismo lugar, pero se pierden los
                  nombres, atributos GPT y GUID únicos de las particiones. Requisitos: como máximo
                  4 particiones primarias, sin particiones extendidas/lógicas y, para MBR, dentro
                  del límite de direccionamiento de 2 TiB. Antes de convertir se validan el MBR
                  protector y el GPT de respaldo. Si el disco es de arranque, revisá la
                  configuración de arranque antes de reiniciar.
                </div>
              )}

              {dialog.kind === "delete" && (
                <div className="warning-box">
                  Se eliminará la entrada de la partición {dialog.partition.number} (
                  {dialog.partition.typeName ?? dialog.partition.typeId},{" "}
                  {formatSize(dialog.partition.sizeBytes)}) del disco {dialog.disk.index}. Los datos
                  no se borran físicamente, pero quedan inaccesibles y pueden sobrescribirse. Esta
                  acción no se puede deshacer.
                </div>
              )}

              {dialog.kind === "create" && (
                <>
                  <div className="field">
                    <label htmlFor="size-input">Tamaño de la nueva partición</label>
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
                        aria-label="Unidad de tamaño"
                      >
                        <option value="MiB">MiB</option>
                        <option value="GiB">GiB</option>
                      </select>
                    </div>
                  </div>
                  <div className="field">
                    <label htmlFor="name-input">Nombre (opcional, solo GPT)</label>
                    <input
                      id="name-input"
                      type="text"
                      maxLength={36}
                      value={partitionName}
                      onChange={(event) => setPartitionName(event.currentTarget.value)}
                      disabled={busy}
                      placeholder="Datos"
                    />
                  </div>
                  <div className="field">
                    <label htmlFor="align-select">Alineación inicial</label>
                    <select
                      id="align-select"
                      value={alignmentBytes}
                      onChange={(event) => setAlignmentBytes(Number(event.currentTarget.value))}
                      disabled={busy}
                    >
                      <option value={MIB}>1 MiB (recomendado)</option>
                      <option value={4096}>4 KiB</option>
                      <option value={512}>512 B</option>
                    </select>
                  </div>
                  {dialog.disk.scheme === "gpt" && (
                    <div className="field">
                      <label htmlFor="create-gpt-type">Tipo GPT</label>
                      <select
                        id="create-gpt-type"
                        value={createGptType}
                        onChange={(event) => setCreateGptType(event.currentTarget.value)}
                        disabled={busy}
                      >
                        {GPT_TYPES.map((type) => (
                          <option key={type.id} value={type.id}>
                            {type.label}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}
                  {dialog.disk.scheme === "mbr" && (
                    <>
                      <div className="field">
                        <label htmlFor="create-mbr-type">Tipo MBR</label>
                        <input
                          id="create-mbr-type"
                          type="text"
                          value={createMbrType}
                          onChange={(event) => setCreateMbrType(event.currentTarget.value)}
                          disabled={busy || createLogical}
                          placeholder="0x07"
                        />
                        <p className="hint">
                          0x07 datos (NTFS/exFAT), 0x0C FAT32, 0x83 Linux, 0x0F extendida. Para
                          particiones lógicas primero creá una partición extendida.
                        </p>
                      </div>
                      <label className="checkbox-field">
                        <input
                          type="checkbox"
                          checked={createLogical}
                          onChange={(event) => setCreateLogical(event.currentTarget.checked)}
                          disabled={busy}
                        />
                        Crear como partición lógica (dentro de la partición extendida)
                      </label>
                      <p className="hint">
                        Las particiones lógicas se numeran desde 5 y usan una cadena de EBR dentro
                        de la partición extendida.
                      </p>
                    </>
                  )}
                  <p className="hint">
                    Se usará el primer espacio libre con esta alineación. En GPT el tipo por
                    defecto es datos básicos de Microsoft.
                  </p>
                </>
              )}

              {dialog.kind === "resize" && (
                <>
                  <div className="field">
                    <label htmlFor="size-input">Tamaño nuevo</label>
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
                        aria-label="Unidad de tamaño"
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
                          Modificar solo la tabla de particiones
                        </label>
                        <p className="hint">
                          En imágenes no se redimensionan sistemas de archivos. Si la partición
                          contiene un FS, esta opción ajusta solo la tabla y puede dejarlo
                          inconsistente.
                        </p>
                      </>
                    )}
                    <p className="hint">
                      Tamaño actual: {formatSize(dialog.partition.sizeBytes)}. En NTFS se
                      redimensiona el sistema de archivos online. En FAT16/FAT32 y exFAT se puede
                      reducir si el final del volumen está libre y ampliar solo dentro de la
                      capacidad ya reservada en las tablas FAT/allocation bitmap; ampliar más allá
                      de ese límite o cruzar el tipo FAT no está soportado. FAT12 también admite
                      shrink/grow dentro del slack. En particiones sin sistema de archivos solo se
                      ajusta la tabla.
                    </p>
                  </div>
                </>
              )}

              {dialog.kind === "move" && (
                <>
                  <div className="field">
                    <label htmlFor="size-input">Desplazamiento</label>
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
                        aria-label="Unidad de tamaño"
                      >
                        <option value="MiB">MiB</option>
                        <option value="GiB">GiB</option>
                      </select>
                    </div>
                  </div>
                  <div className="field">
                    <label htmlFor="direction-input">Dirección</label>
                    <select
                      id="direction-input"
                      value={direction}
                      onChange={(event) =>
                        setDirection(event.currentTarget.value as "forward" | "backward")
                      }
                      disabled={busy}
                    >
                      <option value="forward">Hacia el final del disco (+)</option>
                      <option value="backward">Hacia el inicio del disco (−)</option>
                    </select>
                    <p className="hint">
                      Inicio actual: {formatSize(dialog.partition.offsetBytes)}. Se copian los datos
                      de la partición y luego se actualiza la tabla. En NTFS y FAT se actualizan los
                      sectores ocultos; en FAT32 también el boot sector de respaldo; en exFAT el
                      PartitionOffset y los checksums de ambas regiones de arranque. En discos MBR
                      Windows puede asignar otra letra de unidad al volumen movido.
                    </p>
                  </div>
                </>
              )}

              {dialog.kind === "label" && (
                <>
                  <div className="field">
                    <label htmlFor="volume-label-input">Nueva etiqueta de volumen</label>
                    <input
                      id="volume-label-input"
                      type="text"
                      maxLength={32}
                      value={volumeLabelValue}
                      onChange={(event) => setVolumeLabelValue(event.currentTarget.value)}
                      disabled={busy}
                      placeholder="Datos"
                      autoFocus
                    />
                    <p className="hint">
                      Cambia la etiqueta del volumen montado (NTFS, FAT32 o exFAT) sin formatear ni
                      perder datos. Dejá el campo vacío para quitar la etiqueta.
                    </p>
                  </div>
                </>
              )}

              {dialog.kind === "letter" && (
                <>
                  <div className="field">
                    <label htmlFor="drive-letter-input">Nueva letra de unidad</label>
                    <input
                      id="drive-letter-input"
                      type="text"
                      maxLength={1}
                      value={driveLetterValue}
                      onChange={(event) => setDriveLetterValue(event.currentTarget.value)}
                      disabled={busy}
                      placeholder="E"
                      autoFocus
                    />
                    <p className="hint">
                      Ingresá una letra A-Z para asignarla al volumen de esta partición. Dejá el
                      campo vacío para quitar la letra actual. Cambiar la letra puede afectar accesos
                      directos o rutas que la usen.
                    </p>
                  </div>
                </>
              )}

              {dialog.kind === "format-fs" && (
                <>
                  <div className="warning-box">
                    <strong>Atención:</strong> se formateará la partición {dialog.partition.number} (
                    {formatSize(dialog.partition.sizeBytes)}) del disco {dialog.disk.index}. Todos los
                    datos de esa partición se perderán. Esta acción no se puede deshacer.
                  </div>
                  <div className="field">
                    <label htmlFor="fs-select">Sistema de archivos</label>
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
                    <label htmlFor="fs-label">Etiqueta del volumen</label>
                    <input
                      id="fs-label"
                      type="text"
                      maxLength={32}
                      value={fsLabel}
                      onChange={(event) => setFsLabel(event.currentTarget.value)}
                      disabled={busy}
                      placeholder="Datos"
                    />
                  </div>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={fsQuick}
                      onChange={(event) => setFsQuick(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    Formateo rápido
                  </label>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={fsForceDismount}
                      onChange={(event) => setFsForceDismount(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    Forzar desmontaje si el volumen está en uso
                  </label>
                  <p className="hint">
                    El desmontaje forzado puede interrumpir programas que estén usando el volumen.
                    No usar en el volumen del sistema.
                  </p>
                  <label className="checkbox-field">
                    <input
                      type="checkbox"
                      checked={fsCloseHandles}
                      onChange={(event) => setFsCloseHandles(event.currentTarget.checked)}
                      disabled={busy}
                    />
                    Cerrar aplicaciones que usan el volumen (Restart Manager)
                  </label>
                  <p className="hint">
                    Intenta cerrar Explorer, antivirus, indexador o aplicaciones que tengan abierto
                    el volumen antes de formatear. Puede perder cambios sin guardar en esas
                    aplicaciones.
                  </p>
                </>
              )}

              {dialog.kind === "edit" && (
                <>
                  {dialog.disk.scheme === "gpt" && (
                    <>
                      <div className="field">
                        <label htmlFor="edit-name">Nombre</label>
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
                        <label htmlFor="edit-type">Tipo GPT</label>
                        <select
                          id="edit-type"
                          value={editGptType}
                          onChange={(event) => setEditGptType(event.currentTarget.value)}
                          disabled={busy}
                        >
                          {GPT_TYPES.map((type) => (
                            <option key={type.id} value={type.id}>
                              {type.label}
                            </option>
                          ))}
                          {!GPT_TYPES.some((type) => type.id === editGptType) && (
                            <option value={editGptType}>{editGptType}</option>
                          )}
                        </select>
                        <p className="hint">Tipo actual: {dialog.partition.typeId}</p>
                      </div>
                      <div className="field">
                        <label htmlFor="edit-attrs">Atributos GPT</label>
                        <input
                          id="edit-attrs"
                          type="text"
                          value={editAttributes}
                          onChange={(event) => setEditAttributes(event.currentTarget.value)}
                          disabled={busy}
                        />
                        <p className="hint">Valor hexadecimal (0x...) o decimal.</p>
                      </div>
                    </>
                  )}
                  {dialog.disk.scheme === "mbr" && (
                    <>
                      <div className="field">
                        <label htmlFor="edit-mbr-type">Tipo MBR</label>
                        <input
                          id="edit-mbr-type"
                          type="text"
                          value={editMbrType}
                          onChange={(event) => setEditMbrType(event.currentTarget.value)}
                          disabled={busy}
                          autoFocus
                        />
                        <p className="hint">
                          Por ejemplo 0x07 (NTFS/exFAT) o 0x17 (oculta). Tipo actual:{" "}
                          {dialog.partition.typeId}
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
                          Marcar como partición activa
                        </label>
                      ) : (
                        <p className="hint">
                          Las particiones lógicas no se marcan como activas; el arranque se
                          configura en una partición primaria.
                        </p>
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
                    Ocultar partición
                  </label>
                  <p className="hint">
                    En GPT usa el atributo 62; en MBR cambia el tipo por su variante oculta
                    emparejada (por ejemplo 0x07 ↔ 0x17). Solo se modifican los metadatos de la
                    partición; no se toca el sistema de archivos ni los datos.
                  </p>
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
                Cancelar
              </button>
              <button
                type="button"
                className={dangerDialog ? "danger" : "primary"}
                onClick={() => void execute()}
                disabled={busy}
              >
                {busy ? "Ejecutando..." : confirmLabel(dialog)}
              </button>
            </footer>
          </div>
        </div>
      )}
    </main>
  );
}

export default App;
