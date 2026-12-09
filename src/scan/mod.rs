//! 볼륨을 읽어 index 빌더에 항목을 넣는다. 백엔드별 파일: mft.rs, dir.rs. (W1)

#[cfg(windows)]
pub(crate) mod dir;
#[cfg(windows)]
pub(crate) mod mft;
#[cfg(windows)]
mod ntfs;
#[cfg(windows)]
pub(crate) mod usn;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(windows)]
use crate::index::{raw, Accounting, Entry, Gap, IncrementalInfo, UsnCheckpoint};

#[cfg(windows)]
pub(crate) struct Observations {
    pub entries: Vec<Entry>,
    pub gaps: Vec<Gap>,
    pub accounting: Option<Accounting>,
    pub stable_file_ids: bool,
    pub raw: Option<raw::Image>,
    pub usn: Option<UsnCheckpoint>,
    pub incremental: Option<IncrementalInfo>,
}
