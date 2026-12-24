import {
  Fragment,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent,
} from "react";
import { formatSigned, formatSize } from "./format";
import type { Translate } from "./i18n";
import type { Disk, Partition, PendingMove } from "./types";

const MIB = 1024 * 1024;
const DRAG_SNAP_BYTES = MIB;
const MIN_VISIBLE_PERCENT = 2.6;
const EXTENDED_TYPES = ["0X05", "0X0F", "0X85"];

type DragState = {
  number: number;
  pointerId: number;
  startX: number;
  originOffset: number;
  originalOffset: number;
  minDelta: number;
  maxDelta: number;
  trackWidth: number;
  deltaBytes: number;
};

type DiskBarProps = {
  disk: Disk;
  selectedNumber: number | null;
  pendingMove: PendingMove | null;
  disabled: boolean;
  t: Translate;
  onSelect: (partitionNumber: number) => void;
  onMove: (partitionNumber: number, deltaBytes: number) => void;
};

type BaseItem =
  | {
      key: string;
      kind: "free";
      offsetBytes: number;
      sizeBytes: number;
    }
  | {
      key: string;
      kind: "partition";
      partition: Partition;
      offsetBytes: number;
      sizeBytes: number;
    };

type VisualItem = BaseItem & {
  leftPercent: number;
  widthPercent: number;
};

type LayoutInput = {
  weight: number;
  requireMin: boolean;
};

function isExtendedPartition(partition: Partition): boolean {
  return EXTENDED_TYPES.includes(partition.typeId.toUpperCase());
}

function isLogicalPartition(disk: Disk, partition: Partition): boolean {
  return disk.scheme === "mbr" && partition.number >= 5;
}

function isBootPartition(partition: Partition): boolean {
  return (
    partition.active === true ||
    partition.typeId.toUpperCase() === "0XEF" ||
    partition.typeId.toUpperCase() === "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
  );
}

function partitionRole(partition: Partition): string {
  if (isExtendedPartition(partition)) {
    return "extended";
  }
  const type = partition.typeId.toUpperCase();
  if (type === "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" || type === "0XEF") {
    return "efi";
  }
  if (type === "E3C9E316-0B5C-4DB8-817D-F92DF00215AE") {
    return "msr";
  }
  if (type === "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" || type === "0X27") {
    return "recovery";
  }
  if (
    type === "0FC63DAF-8483-4772-8E79-3D69D8477DE4" ||
    type === "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" ||
    type === "0X83" ||
    type === "0X82"
  ) {
    return "linux";
  }
  if (partition.hidden) {
    return "hidden";
  }
  if (isBootPartition(partition)) {
    return "boot";
  }
  return "data";
}

function partitionLabel(partition: Partition, t: Translate): string {
  return partition.name ?? partition.typeName ?? t("partition.title", { number: partition.number });
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

function snapDelta(deltaBytes: number): number {
  return Math.round(deltaBytes / DRAG_SNAP_BYTES) * DRAG_SNAP_BYTES;
}

function baseItems(
  partitions: Partition[],
  rangeStart: number,
  rangeEnd: number,
  prefix: string,
): BaseItem[] {
  const sorted = [...partitions].sort((a, b) => a.offsetBytes - b.offsetBytes);
  const items: BaseItem[] = [];
  let cursor = rangeStart;
  for (const partition of sorted) {
    const start = clamp(partition.offsetBytes, rangeStart, rangeEnd);
    const end = clamp(partition.offsetBytes + partition.sizeBytes, start, rangeEnd);
    if (start > cursor) {
      items.push({
        key: `${prefix}-free-${cursor}`,
        kind: "free",
        offsetBytes: cursor,
        sizeBytes: start - cursor,
      });
    }
    if (end > start) {
      items.push({
        key: `${prefix}-partition-${partition.number}`,
        kind: "partition",
        partition,
        offsetBytes: start,
        sizeBytes: end - start,
      });
    }
    cursor = Math.max(cursor, end);
  }
  if (cursor < rangeEnd) {
    items.push({
      key: `${prefix}-free-${cursor}`,
      kind: "free",
      offsetBytes: cursor,
      sizeBytes: rangeEnd - cursor,
    });
  }
  return items;
}

function computeLayout(items: BaseItem[], minPercent: number): VisualItem[] {
  if (items.length === 0) {
    return [];
  }
  const inputs: LayoutInput[] = items.map((item) => ({
    weight: item.sizeBytes,
    requireMin: item.kind === "partition",
  }));
  const totalWeight = inputs.reduce((sum, item) => sum + item.weight, 0);
  if (totalWeight <= 0) {
    return items.map((item) => ({ ...item, leftPercent: 0, widthPercent: 0 }));
  }
  const raw = inputs.map((item) => (item.weight / totalWeight) * 100);
  const fixed = new Array<boolean>(items.length).fill(false);
  let widths = raw.slice();

  for (let iteration = 0; iteration < items.length; iteration += 1) {
    const fixedCount = fixed.filter(Boolean).length;
    if (fixedCount * minPercent > 100) {
      widths = raw.slice();
      break;
    }
    let remainingWeight = 0;
    for (let index = 0; index < items.length; index += 1) {
      if (!fixed[index]) {
        remainingWeight += inputs[index].weight;
      }
    }
    const available = 100 - fixedCount * minPercent;
    let changed = false;
    for (let index = 0; index < items.length; index += 1) {
      if (fixed[index]) {
        continue;
      }
      const width =
        remainingWeight > 0 ? (inputs[index].weight / remainingWeight) * available : 0;
      if (inputs[index].requireMin && width < minPercent) {
        fixed[index] = true;
        changed = true;
        break;
      }
    }
    if (!changed) {
      for (let index = 0; index < items.length; index += 1) {
        widths[index] = fixed[index]
          ? minPercent
          : remainingWeight > 0
            ? (inputs[index].weight / remainingWeight) * available
            : 0;
      }
      break;
    }
    if (iteration === items.length - 1) {
      widths = raw.slice();
    }
  }

  let left = 0;
  return items.map((item, index) => {
    const width = widths[index];
    const visual = { ...item, leftPercent: left, widthPercent: width };
    left += width;
    return visual;
  });
}

function moveBounds(
  disk: Disk,
  partition: Partition,
  offset: number,
  displayed: Partition[],
  isLogical: boolean,
): { minOffset: number; maxOffset: number } {
  const usableStart = Math.max(0, disk.usableStartBytes ?? 0);
  const usableEnd = Math.min(
    disk.sizeBytes,
    disk.usableEndBytes > 0 ? disk.usableEndBytes : disk.sizeBytes,
  );
  let minOffset = usableStart;
  let maxOffset = Math.max(usableStart, usableEnd - partition.sizeBytes);

  if (isLogical) {
    const container = displayed.find(isExtendedPartition);
    if (container) {
      minOffset = Math.max(minOffset, container.offsetBytes + disk.sectorSize);
      maxOffset = Math.min(
        maxOffset,
        container.offsetBytes + container.sizeBytes - partition.sizeBytes,
      );
    }
  }

  const partitionEnd = offset + partition.sizeBytes;
  for (const other of displayed) {
    if (other.number === partition.number) {
      continue;
    }
    if (!isLogical && isLogicalPartition(disk, other)) {
      continue;
    }
    if (isLogical && !isLogicalPartition(disk, other)) {
      continue;
    }
    const otherEnd = other.offsetBytes + other.sizeBytes;
    if (otherEnd <= offset) {
      minOffset = Math.max(minOffset, otherEnd);
    } else if (other.offsetBytes >= partitionEnd) {
      maxOffset = Math.min(maxOffset, other.offsetBytes - partition.sizeBytes);
    }
  }

  return { minOffset, maxOffset };
}

export function DiskBar({
  disk,
  selectedNumber,
  pendingMove,
  disabled,
  t,
  onSelect,
  onMove,
}: DiskBarProps) {
  const trackRef = useRef<HTMLDivElement | null>(null);
  const [drag, setDrag] = useState<DragState | null>(null);

  const displayed = useMemo(
    () =>
      disk.partitions
        .map((partition) => {
          if (
            pendingMove &&
            pendingMove.partitionNumber === partition.number &&
            pendingMove.deltaBytes !== 0
          ) {
            return {
              ...partition,
              offsetBytes: partition.offsetBytes + pendingMove.deltaBytes,
            };
          }
          return partition;
        })
        .sort((a, b) => a.offsetBytes - b.offsetBytes),
    [disk.partitions, pendingMove],
  );

  const effectivePartitions = useMemo(() => {
    if (!drag) {
      return displayed;
    }
    const previewOffset = drag.originOffset + drag.deltaBytes;
    return displayed
      .map((partition) =>
        partition.number === drag.number
          ? { ...partition, offsetBytes: previewOffset }
          : partition,
      )
      .sort((a, b) => a.offsetBytes - b.offsetBytes);
  }, [displayed, drag]);

  const visualItems = useMemo(() => {
    const topLevel = effectivePartitions.filter(
      (partition) => !isLogicalPartition(disk, partition),
    );
    return computeLayout(baseItems(topLevel, 0, disk.sizeBytes, "top"), MIN_VISIBLE_PERCENT);
  }, [disk, effectivePartitions]);

  useEffect(() => {
    if (!drag) {
      return;
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setDrag(null);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [drag]);

  const startDrag = (
    event: PointerEvent<HTMLButtonElement>,
    partition: Partition,
    currentOffset: number,
  ) => {
    onSelect(partition.number);
    if (disabled || isExtendedPartition(partition)) {
      return;
    }
    const logical = isLogicalPartition(disk, partition);
    const { minOffset, maxOffset } = moveBounds(disk, partition, currentOffset, displayed, logical);
    const minDelta = minOffset - currentOffset;
    const maxDelta = maxOffset - currentOffset;
    if (minDelta > maxDelta || (minDelta >= 0 && maxDelta <= 0)) {
      return;
    }
    const trackWidth = trackRef.current?.getBoundingClientRect().width ?? 0;
    if (trackWidth <= 0) {
      return;
    }
    event.preventDefault();
    event.currentTarget.setPointerCapture(event.pointerId);
    const original = disk.partitions.find(
      (candidate) => candidate.number === partition.number,
    );
    setDrag({
      number: partition.number,
      pointerId: event.pointerId,
      startX: event.clientX,
      originOffset: currentOffset,
      originalOffset: original?.offsetBytes ?? partition.offsetBytes,
      minDelta,
      maxDelta,
      trackWidth,
      deltaBytes: 0,
    });
  };

  const updateDrag = (event: PointerEvent<HTMLButtonElement>) => {
    if (!drag || drag.pointerId !== event.pointerId) {
      return;
    }
    const rawDelta = ((event.clientX - drag.startX) / drag.trackWidth) * disk.sizeBytes;
    const nextDelta = clamp(snapDelta(rawDelta), drag.minDelta, drag.maxDelta);
    setDrag((current) => (current ? { ...current, deltaBytes: nextDelta } : current));
  };

  const finishDrag = (event: PointerEvent<HTMLButtonElement>, commit: boolean) => {
    if (!drag || drag.pointerId !== event.pointerId) {
      return;
    }
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
    const finished = drag;
    setDrag(null);
    if (commit && finished.deltaBytes !== 0) {
      const totalDelta = finished.originOffset + finished.deltaBytes - finished.originalOffset;
      if (totalDelta !== 0) {
        onMove(finished.number, totalDelta);
      }
    }
  };

  const dragPartition = drag
    ? effectivePartitions.find((partition) => partition.number === drag.number) ?? null
    : null;
  const previewOffset = dragPartition ? dragPartition.offsetBytes : null;

  const renderSegment = (item: VisualItem, nested = false) => {
    if (item.kind === "free") {
      if (item.widthPercent <= 0) {
        return null;
      }
      const showCaption = item.widthPercent > (nested ? 14 : 8);
      return (
        <div
          key={item.key}
          className={nested ? "disk-free nested-free" : "disk-free"}
          style={{
            left: `${item.leftPercent}%`,
            width: `${item.widthPercent}%`,
          }}
          title={`${t("disk.freeSpace")} · ${formatSize(item.sizeBytes)} · ${formatSize(item.offsetBytes)}`}
        >
          {showCaption && (
            <span className="segment-caption">
              {t("disk.freeSpace")} · {formatSize(item.sizeBytes)}
            </span>
          )}
        </div>
      );
    }

    const partition = item.partition;
    const extended = isExtendedPartition(partition);
    const logical = isLogicalPartition(disk, partition);
    const dragging = drag?.number === partition.number;
    const label = partitionLabel(partition, t);
    const role = partitionRole(partition);
    const classes = [
      "partition-segment",
      `role-${role}`,
      extended ? "is-extended" : "",
      logical ? "is-logical" : "",
      partition.hidden ? "is-hidden" : "",
      isBootPartition(partition) ? "is-boot" : "",
      selectedNumber === partition.number ? "is-selected" : "",
      dragging ? "is-dragging" : "",
    ]
      .filter(Boolean)
      .join(" ");

    return (
      <button
        key={item.key}
        type="button"
        className={classes}
        style={{
          left: `${item.leftPercent}%`,
          width: `${item.widthPercent}%`,
        }}
        title={
          extended
            ? t("bar.extendedTitle", {
                number: partition.number,
                size: formatSize(partition.sizeBytes),
                offset: formatSize(partition.offsetBytes),
              })
            : t("bar.partitionTitle", {
                number: partition.number,
                label,
                size: formatSize(partition.sizeBytes),
                offset: formatSize(partition.offsetBytes),
              })
        }
        aria-label={t("bar.roleLabel", { number: partition.number, label })}
        aria-pressed={selectedNumber === partition.number}
        onPointerDown={(event) =>
          startDrag(event, partition, partition.offsetBytes)
        }
        onPointerMove={updateDrag}
        onPointerUp={(event) => finishDrag(event, true)}
        onPointerCancel={(event) => finishDrag(event, false)}
        onKeyDown={(event) => {
          if (disabled || extended || (event.key !== "ArrowLeft" && event.key !== "ArrowRight")) {
            return;
          }
          const original = disk.partitions.find(
            (candidate) => candidate.number === partition.number,
          );
          if (!original) {
            return;
          }
          const direction = event.key === "ArrowLeft" ? -1 : 1;
          const logicalPartition = isLogicalPartition(disk, partition);
          const bounds = moveBounds(
            disk,
            partition,
            partition.offsetBytes,
            displayed,
            logicalPartition,
          );
          const nextOffset = clamp(
            partition.offsetBytes + direction * DRAG_SNAP_BYTES,
            bounds.minOffset,
            bounds.maxOffset,
          );
          if (nextOffset !== partition.offsetBytes) {
            onMove(partition.number, nextOffset - original.offsetBytes);
          }
          onSelect(partition.number);
          event.preventDefault();
        }}
      >
        <span className="segment-index">#{partition.number}</span>
        {item.widthPercent >= 4.5 && <span className="segment-name">{label}</span>}
        {!logical && item.widthPercent >= 12 && (
          <span className="segment-size">{formatSize(partition.sizeBytes)}</span>
        )}
      </button>
    );
  };

  const renderExtendedChildren = (extendedItem: VisualItem) => {
    if (extendedItem.kind !== "partition" || !isExtendedPartition(extendedItem.partition)) {
      return null;
    }
    const container = extendedItem.partition;
    const containerStart = container.offsetBytes;
    const containerEnd = container.offsetBytes + container.sizeBytes;
    const logicals = effectivePartitions.filter(
      (partition) =>
        isLogicalPartition(disk, partition) &&
        partition.offsetBytes >= containerStart &&
        partition.offsetBytes + partition.sizeBytes <= containerEnd,
    );
    if (logicals.length === 0) {
      return null;
    }
    const containerWidth = Math.max(extendedItem.widthPercent, 0.1);
    const minRelative = Math.min(
      (MIN_VISIBLE_PERCENT / containerWidth) * 100,
      80 / Math.max(logicals.length, 1),
    );
    const nested = computeLayout(
      baseItems(logicals, containerStart, containerEnd, "nested"),
      minRelative,
    );
    return nested.map((item) => {
      if (item.kind === "free") {
        const left = extendedItem.leftPercent + (item.leftPercent / 100) * containerWidth;
        const width = (item.widthPercent / 100) * containerWidth;
        if (width <= 0.01) {
          return null;
        }
        return (
          <div
            key={item.key}
            className="disk-free nested-free"
            style={{
              left: `${left}%`,
              width: `${width}%`,
            }}
            title={`${t("disk.freeSpace")} · ${formatSize(item.sizeBytes)} · ${formatSize(item.offsetBytes)}`}
          />
        );
      }
      const mapped: VisualItem = {
        ...item,
        leftPercent: extendedItem.leftPercent + (item.leftPercent / 100) * containerWidth,
        widthPercent: (item.widthPercent / 100) * containerWidth,
      };
      return renderSegment(mapped, true);
    });
  };

  return (
    <div className="disk-bar-wrap">
      <div
        ref={trackRef}
        className="disk-bar-track"
        role="group"
        aria-label={t("disk.barTrackLabel", {
          target: disk.imagePath
            ? t("target.image", { path: disk.imagePath })
            : t("target.disk", { index: disk.index }),
        })}
        title={t("disk.usableArea", {
          from: formatSize(disk.usableStartBytes ?? 0),
          to: formatSize(disk.usableEndBytes > 0 ? disk.usableEndBytes : disk.sizeBytes),
        })}
      >
        {visualItems.map((item) => (
          <Fragment key={item.key}>
            {renderSegment(item)}
            {item.kind === "partition" && renderExtendedChildren(item)}
          </Fragment>
        ))}
      </div>

      {drag && dragPartition && previewOffset !== null && (
        <p className="drag-status" role="status">
          {t("bar.dragStatus", {
            number: dragPartition.number,
            delta: formatSigned(drag.deltaBytes),
            offset: formatSize(previewOffset),
          })}
          {drag.deltaBytes === 0 ? ` · ${t("bar.dragHint")}` : ""}
        </p>
      )}

      {disk.partitions.length === 0 && (
        <p className="hint disk-bar-empty">{t("disk.noPartitions")}</p>
      )}
    </div>
  );
}
