pub mod disk;
pub mod error;
pub mod partition;

pub use disk::{DiskInfo, enumerate_disks};
pub use error::{Error, Result};
pub use partition::{GptTable, MbrTable, PartitionInfo, PartitionTable};
