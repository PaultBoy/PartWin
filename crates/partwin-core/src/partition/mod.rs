pub mod convert;
pub mod gpt;
pub mod mbr;
pub mod table;

/// A partition entry normalized from any partition table format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionInfo {
    /// 1-based entry number within the partition table.
    pub number: u32,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    /// GUID for GPT entries, `0xNN` for MBR entries.
    pub type_id: String,
    pub type_name: Option<String>,
    pub name: Option<String>,
    pub unique_id: Option<String>,
    pub attributes: Option<u64>,
    /// MBR active/bootable flag; None for GPT entries.
    pub active: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptTable {
    pub disk_guid: String,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub partitions: Vec<PartitionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbrTable {
    pub disk_signature: u32,
    pub partitions: Vec<PartitionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionTable {
    Gpt(GptTable),
    Mbr(MbrTable),
    /// Valid MBR/GPT structures were not found on the disk.
    Unknown,
}
