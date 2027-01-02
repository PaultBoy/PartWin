import { useMemo, useRef, type KeyboardEvent, type PointerEvent } from "react";
import { formatSize } from "./format";
import type { Translate } from "./i18n";
import type { Disk, Partition } from "./types";

const MIB = 1024 * 1024;
const EXTENDED_TYPES = ["0X05", "0X0F", "0X85"];

export type ResizeBounds = {
  minBytes: number;
  maxBytes: number;
  snapBytes: number;
};

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

function isExtendedPartition(partition: Partition): boolean {
  return EXTENDED_TYPES.includes(partition.typeId.toUpperCase());
}

function isLogicalPartition(disk: Disk, partition: Partition): boolean {
  return disk.scheme === "mbr" && partition.number >= 5;
}

export function resizeBounds(disk: Disk, partition: Partition): ResizeBounds {
  const usableEnd = Math.min(
    disk.sizeBytes,
    disk.usableEndBytes > 0 ? disk.usableEndBytes : disk.sizeBytes,
  );
  const start = partition.offsetBytes;
  const currentEnd = start + partition.sizeBytes;
  let limit = usableEnd;
  if (isLogicalPartition(disk, partition)) {
    const container = disk.partitions.find(isExtendedPartition);
    if (container) {
      limit = Math.min(limit, container.offsetBytes + container.sizeBytes);
    }
  }
  for (const other of disk.partitions) {
    if (other.number === partition.number) {
      continue;
    }
    if (isLogicalPartition(disk, partition)) {
      if (!isLogicalPartition(disk, other)) {
        continue;
      }
    } else if (isLogicalPartition(disk, other)) {
      continue;
    }
    if (other.offsetBytes >= currentEnd && other.offsetBytes < limit) {
      limit = other.offsetBytes;
    }
  }
  const maxBytes = Math.max(partition.sizeBytes, limit - start);
  const snapBytes =
    partition.sizeBytes >= MIB
      ? MIB
      : Math.max(disk.sectorSize || 512, partition.sizeBytes);
  const minBytes = Math.min(partition.sizeBytes, MIB);
  return { minBytes, maxBytes, snapBytes };
}

type ResizeBarProps = {
  disk: Disk;
  partition: Partition;
  sizeBytes: number;
  disabled: boolean;
  t: Translate;
  onChange: (bytes: number) => void;
};

export function ResizeBar({
  disk,
  partition,
  sizeBytes,
  disabled,
  t,
  onChange,
}: ResizeBarProps) {
  const trackRef = useRef<HTMLDivElement | null>(null);
  const bounds = useMemo(() => resizeBounds(disk, partition), [disk, partition]);
  const { minBytes, maxBytes, snapBytes } = bounds;
  const selected = clamp(sizeBytes, minBytes, maxBytes);
  const selectedPercent = maxBytes > 0 ? (selected / maxBytes) * 100 : 0;
  const currentPercent =
    maxBytes > 0 ? Math.min(100, (partition.sizeBytes / maxBytes) * 100) : 0;
  const freeBytes = Math.max(0, maxBytes - selected);
  const freePercent = Math.max(0, 100 - selectedPercent);
  const rangeDisabled = disabled || maxBytes <= minBytes;

  const snap = (value: number) =>
    clamp(Math.round(value / snapBytes) * snapBytes, minBytes, maxBytes);

  const updateFromClientX = (clientX: number) => {
    const rect = trackRef.current?.getBoundingClientRect();
    if (!rect || rect.width <= 0) {
      return;
    }
    const ratio = clamp((clientX - rect.left) / rect.width, 0, 1);
    const next = snap(ratio * maxBytes);
    if (next !== selected) {
      onChange(next);
    }
  };

  const onPointerDown = (event: PointerEvent<HTMLDivElement>) => {
    if (rangeDisabled) {
      return;
    }
    event.preventDefault();
    event.currentTarget.setPointerCapture(event.pointerId);
    updateFromClientX(event.clientX);
  };

  const onPointerMove = (event: PointerEvent<HTMLDivElement>) => {
    if (rangeDisabled || !event.currentTarget.hasPointerCapture(event.pointerId)) {
      return;
    }
    updateFromClientX(event.clientX);
  };

  const onPointerUp = (event: PointerEvent<HTMLDivElement>) => {
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (rangeDisabled) {
      return;
    }
    let next: number | null = null;
    switch (event.key) {
      case "ArrowLeft":
      case "ArrowDown":
        next = snap(selected - snapBytes);
        break;
      case "ArrowRight":
      case "ArrowUp":
        next = snap(selected + snapBytes);
        break;
      case "Home":
        next = minBytes;
        break;
      case "End":
        next = maxBytes;
        break;
      default:
        return;
    }
    event.preventDefault();
    if (next !== selected) {
      onChange(next);
    }
  };

  return (
    <div className="resize-bar-wrap">
      <div
        ref={trackRef}
        className={rangeDisabled ? "resize-track is-disabled" : "resize-track"}
        role="slider"
        tabIndex={rangeDisabled ? -1 : 0}
        aria-label={t("resize.barLabel", { number: partition.number })}
        aria-valuemin={minBytes}
        aria-valuemax={maxBytes}
        aria-valuenow={selected}
        aria-valuetext={formatSize(selected)}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
        onKeyDown={onKeyDown}
      >
        <div
          className="resize-current-marker"
          style={{ left: `${currentPercent}%` }}
          title={t("resize.current", { size: formatSize(partition.sizeBytes) })}
        />
        <div
          className="resize-selected"
          style={{ width: `${selectedPercent}%` }}
        >
          {selectedPercent > 12 && (
            <span className="resize-selected-label">
              {t("resize.selected", { size: formatSize(selected) })}
            </span>
          )}
        </div>
        <div
          className="resize-free"
          style={{ left: `${selectedPercent}%`, width: `${freePercent}%` }}
        >
          {freePercent > 18 && (
            <span>{t("resize.freeContiguous", { size: formatSize(freeBytes) })}</span>
          )}
        </div>
        <div
          className="resize-handle"
          style={{ left: `${selectedPercent}%` }}
          aria-hidden="true"
        />
      </div>
      <div className="resize-bar-legend">
        <span>{t("resize.current", { size: formatSize(partition.sizeBytes) })}</span>
        <span>{t("resize.selected", { size: formatSize(selected) })}</span>
        <span>{t("resize.max", { size: formatSize(maxBytes) })}</span>
      </div>
      <p className="hint">{t("resize.barHint")}</p>
    </div>
  );
}
