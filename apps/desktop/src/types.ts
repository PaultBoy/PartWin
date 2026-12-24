export type Partition = {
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

export type Disk = {
  index: number;
  path: string;
  imagePath: string | null;
  sizeBytes: number;
  usableStartBytes: number;
  usableEndBytes: number;
  sectorSize: number;
  scheme: "gpt" | "mbr" | "unknown";
  diskGuid: string | null;
  diskSignature: number | null;
  partitions: Partition[];
};

export type PendingMove = {
  partitionNumber: number;
  deltaBytes: number;
};
