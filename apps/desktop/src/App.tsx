import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./App.css";

type Partition = {
  number: number;
  offsetBytes: number;
  sizeBytes: number;
  typeId: string;
  typeName: string | null;
  name: string | null;
  uniqueId: string | null;
  attributes: number | null;
};

type Disk = {
  index: number;
  path: string;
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

type SizeUnit = "MiB" | "GiB";

type DialogState =
  | { kind: "create"; disk: Disk }
  | { kind: "format"; disk: Disk; scheme: "gpt" | "mbr" }
  | { kind: "delete"; disk: Disk; partition: Partition }
  | { kind: "resize"; disk: Disk; partition: Partition }
  | { kind: "move"; disk: Disk; partition: Partition };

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

function dialogTitle(dialog: DialogState): string {
  switch (dialog.kind) {
    case "create":
      return `Crear partición en Disco ${dialog.disk.index}`;
    case "format":
      return `Formatear Disco ${dialog.disk.index} como ${dialog.scheme.toUpperCase()}`;
    case "delete":
      return `Eliminar partición ${dialog.partition.number} del Disco ${dialog.disk.index}`;
    case "resize":
      return `Redimensionar partición ${dialog.partition.number} del Disco ${dialog.disk.index}`;
    case "move":
      return `Mover partición ${dialog.partition.number} del Disco ${dialog.disk.index}`;
  }
}

function confirmLabel(dialog: DialogState): string {
  switch (dialog.kind) {
    case "create":
      return "Crear partición";
    case "format":
      return "Formatear";
    case "delete":
      return "Eliminar";
    case "resize":
      return "Redimensionar";
    case "move":
      return "Mover";
  }
}

function App() {
  const [disks, setDisks] = useState<Disk[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [recoveryNotice, setRecoveryNotice] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [dialog, setDialog] = useState<DialogState | null>(null);
  const [dialogError, setDialogError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [sizeValue, setSizeValue] = useState("1");
  const [sizeUnit, setSizeUnit] = useState<SizeUnit>("GiB");
  const [partitionName, setPartitionName] = useState("");
  const [direction, setDirection] = useState<"forward" | "backward">("forward");

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      setDisks(await invoke<Disk[]>("list_disks"));
      setError(null);
    } catch (err) {
      setDisks([]);
      setError(String(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    const bootstrap = async () => {
      try {
        const recoveries = await invoke<JournalRecovery[]>("recover_journals");
        const relevant = recoveries.filter(
          (recovery) => recovery.restoredRecords > 0 || recovery.error,
        );
        if (!cancelled && relevant.length > 0) {
          setRecoveryNotice(
            relevant
              .map((recovery) =>
                recovery.error
                  ? `Disco ${recovery.diskIndex}: no se pudo recuperar el journal (${recovery.error})`
                  : `Disco ${recovery.diskIndex}: journal recuperado (${recovery.restoredRecords} regiones restauradas)`,
              )
              .join(" · "),
          );
        }
      } catch (err) {
        if (!cancelled) {
          setRecoveryNotice(`No se pudieron revisar journals pendientes: ${err}`);
        }
      }
      if (!cancelled) {
        await refresh();
      }
    };
    void bootstrap();
    return () => {
      cancelled = true;
    };
  }, [refresh]);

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
    setDirection("forward");
    setDialog(next);
  };

  const closeDialog = () => {
    if (!busy) {
      setDialog(null);
      setDialogError(null);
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
        command = "create_partition";
        args = {
          diskIndex: dialog.disk.index,
          sizeBytes: bytes,
          name: partitionName.trim() || null,
          alignmentBytes: MIB,
          gptTypeGuid: null,
          mbrType: null,
        };
        break;
      }
      case "format":
        command = "format_disk";
        args = { diskIndex: dialog.disk.index, scheme: dialog.scheme };
        break;
      case "delete":
        command = "delete_partition";
        args = {
          diskIndex: dialog.disk.index,
          partitionNumber: dialog.partition.number,
        };
        break;
      case "resize": {
        if (bytes === null) {
          setDialogError("Ingresá un tamaño nuevo válido mayor que 0.");
          return;
        }
        command = "resize_partition";
        args = {
          diskIndex: dialog.disk.index,
          partitionNumber: dialog.partition.number,
          newSizeBytes: bytes,
          tableOnly: false,
        };
        break;
      }
      case "move": {
        if (bytes === null) {
          setDialogError("Ingresá un desplazamiento válido mayor que 0.");
          return;
        }
        command = "move_partition";
        args = {
          diskIndex: dialog.disk.index,
          partitionNumber: dialog.partition.number,
          deltaBytes: direction === "forward" ? bytes : -bytes,
        };
        break;
      }
    }

    setBusy(true);
    try {
      await invoke(command, args);
      setDialog(null);
      await refresh();
    } catch (err) {
      setDialogError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const formatDialog = dialog?.kind === "format" || dialog?.kind === "delete";

  return (
    <main className="app">
      <header className="app-header">
        <div>
          <h1>PartWin</h1>
          <p>Gestor de particiones para Windows</p>
        </div>
        <button type="button" onClick={() => void refresh()} disabled={loading || busy}>
          {loading ? "Leyendo..." : "Actualizar"}
        </button>
      </header>

      {recoveryNotice && (
        <div className="notice" role="status">
          {recoveryNotice}
        </div>
      )}

      {error && (
        <div className="error" role="alert">
          {error}
        </div>
      )}

      {!loading && !error && disks.length === 0 && (
        <p className="empty">No se encontraron discos físicos.</p>
      )}

      <section className="disks">
        {disks.map((disk) => (
          <article className="disk" key={disk.index}>
            <header className="disk-header">
              <div>
                <h2>
                  Disco {disk.index} <span className="path">{disk.path}</span>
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
                    disabled={busy}
                  >
                    Crear partición
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "format", disk, scheme: "gpt" })}
                    disabled={busy}
                  >
                    Formatear GPT
                  </button>
                  <button
                    type="button"
                    className="small"
                    onClick={() => openDialog({ kind: "format", disk, scheme: "mbr" })}
                    disabled={busy}
                  >
                    Formatear MBR
                  </button>
                </div>
              </div>
            </header>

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
                              onClick={() => openDialog({ kind: "resize", disk, partition })}
                              disabled={busy}
                            >
                              Redimensionar
                            </button>
                            <button
                              type="button"
                              className="small"
                              onClick={() => openDialog({ kind: "move", disk, partition })}
                              disabled={busy}
                            >
                              Mover
                            </button>
                            <button
                              type="button"
                              className="small danger"
                              onClick={() => openDialog({ kind: "delete", disk, partition })}
                              disabled={busy}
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
        ))}
      </section>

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
              {dialog.kind === "format" && (
                <div className="warning-box">
                  <strong>Atención:</strong> se reescribirá la tabla de particiones del disco{" "}
                  {dialog.disk.index} ({dialog.disk.path}) como{" "}
                  {dialog.scheme.toUpperCase()}. Las particiones existentes y sus datos quedarán
                  inaccesibles o se perderán. Esta acción requiere permisos de administrador y no
                  se puede deshacer.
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
                  <p className="hint">
                    Se usará el primer espacio libre alineado a 1 MiB. Tipo: datos básicos en GPT
                    (0x07 en MBR).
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
                    <p className="hint">
                      Tamaño actual: {formatSize(dialog.partition.sizeBytes)}. En NTFS se
                      redimensiona el sistema de archivos online. En FAT16/FAT32 y exFAT se puede
                      reducir si el final del volumen está libre y ampliar solo dentro de la
                      capacidad ya reservada en las tablas FAT/allocation bitmap; ampliar más allá
                      de ese límite no está soportado. FAT12 no soporta resize. En particiones sin
                      sistema de archivos solo se ajusta la tabla.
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
                className={formatDialog ? "danger" : "primary"}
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
