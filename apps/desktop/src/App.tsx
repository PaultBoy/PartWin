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

function App() {
  const [disks, setDisks] = useState<Disk[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);

  const refresh = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setDisks(await invoke<Disk[]>("list_disks"));
    } catch (err) {
      setDisks([]);
      setError(String(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  return (
    <main className="app">
      <header className="app-header">
        <div>
          <h1>PartWin</h1>
          <p>Gestor de particiones para Windows</p>
        </div>
        <button type="button" onClick={() => void refresh()} disabled={loading}>
          {loading ? "Leyendo..." : "Actualizar"}
        </button>
      </header>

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
              <span className="count">
                {disk.partitions.length} partición{disk.partitions.length === 1 ? "" : "es"}
              </span>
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
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </article>
        ))}
      </section>
    </main>
  );
}

export default App;
