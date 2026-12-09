//! 계약 파일. 스캔 결과를 읽는 유일한 통로다. 시그니처를 바꾸려면 총괄에게 먼저 알린다.
//! 구현(스냅샷 포맷, 빌더, 집계)은 이 폴더의 다른 파일에 둔다.

mod builder;
mod memory;
pub(crate) mod raw;
pub(crate) mod snapshot;

pub use builder::{Entry, IndexBuilder};
pub use memory::MemoryIndex;

pub type NodeId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// 정션, 심볼릭 링크, 마운트 지점(재분석 태그로 식별). 따라가지 않으며 하위 용량은 0이다.
    /// 그 밖의 재분석 항목(클라우드 파일 등)은 File/Dir로 두고 관측한 할당량을 보존한다.
    Link,
}

/// Stat.flags 비트.
pub mod flags {
    pub const SPARSE: u32 = 1;
    pub const COMPRESSED: u32 = 1 << 1;
    /// 클라우드 플레이스홀더 등 내용이 디스크에 없는 파일.
    pub const OFFLINE: u32 = 1 << 2;
    pub const HIDDEN: u32 = 1 << 3;
    pub const SYSTEM: u32 = 1 << 4;
    /// 이 디렉터리(또는 그 하위 일부)를 읽지 못했다. 용량은 하한값이다.
    pub const INCOMPLETE: u32 = 1 << 5;
}

/// 노드 하나 = 경로 하나. 하드링크된 파일은 경로마다 노드가 있고 file_id가 같다.
/// 시각은 모두 유닉스 초(UTC), 모르면 0.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub kind: Kind,
    pub flags: u32,
    /// 파일: 논리 크기. 디렉터리: 하위 고유 파일의 합.
    pub logical: u64,
    /// 파일: 디스크 할당 크기. 디렉터리: 하위의 고유 file_id를 한 번씩만 센 합.
    pub allocated: u64,
    /// 이 노드(하위 전체)를 지우면 실제로 돌아오는 바이트.
    /// 하위 밖에 링크가 남는 하드링크 파일은 0으로 친다. 항상 reclaimable <= allocated.
    pub reclaimable: u64,
    /// 하위 파일 수와 디렉터리 수(자신 제외). 파일 노드는 0.
    pub files: u64,
    pub dirs: u64,
    pub created: i64,
    /// 자신의 수정 시각.
    pub modified: i64,
    /// 하위 파일 중 가장 최근 수정 시각. 파일은 modified와 같다.
    pub newest: i64,
    pub file_id: u64,
    /// 확인된 전체 하드링크 수. 0은 미확인. 디렉터리는 1.
    /// 미확인이거나 관측된 경로 수와 다르면 그 파일의 reclaimable은 0(하한)이다.
    pub links: u32,
}

#[derive(Clone, Debug)]
pub struct Gap {
    pub path: String,
    /// 예: "access_denied", "io_error", "changed_during_scan"
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Accounting {
    /// NTFS에 실제로 할당된 클러스터 바이트. 예약된 여유 공간은 제외한다.
    pub physical_used_bytes: u64,
    /// NTFS가 예약한 미할당 클러스터 바이트.
    pub reserved_free_bytes: u64,
    /// 관측한 비상주 비-$DATA 속성의 할당 바이트. 읽지 못한 속성은 포함하지 않는다.
    pub non_data_metadata_bytes: u64,
    /// 볼륨 클러스터 카운터를 읽은 시각(유닉스 초 UTC).
    pub observed_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsnCheckpoint {
    pub journal_id: u64,
    /// 다음 읽기가 시작되는 배타적 경계.
    pub next_usn: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IncrementalInfo {
    pub base_snapshot_id: String,
    /// 이 증분 계보를 시작한 전체 스캔. 이전 형식에는 비어 있다.
    #[serde(default)]
    pub base_full_snapshot_id: String,
    #[serde(default)]
    pub base_full_observed_at: i64,
    pub changed_records: u64,
    pub chain_length: u32,
}

#[derive(Clone, Debug)]
pub struct Meta {
    pub snapshot_id: String,
    /// 예: "C:"
    pub volume: String,
    /// 볼륨 GUID 경로. 다른 볼륨에 같은 문자가 연결됐을 때 스냅샷을 구분한다.
    pub volume_guid: String,
    /// "mft" 또는 "dir"
    pub backend: String,
    /// Stat.file_id를 같은 볼륨의 다른 스냅샷과 비교할 수 있는지 나타낸다.
    pub stable_file_ids: bool,
    pub started_at: i64,
    pub finished_at: i64,
    pub nodes: u64,
    pub volume_size: u64,
    pub volume_free: u64,
    /// dir 및 이전 스냅샷은 미측정(None). 측정한 항목이 없을 때만 그 바이트 값이 0이다.
    /// 스캔 중 볼륨이 변할 수 있으므로 음수인 미관측 잔차는 0으로 표시한다.
    pub accounting: Option<Accounting>,
    /// 이 스냅샷과 원자적으로 게시된 USN 경계.
    pub usn: Option<UsnCheckpoint>,
    pub incremental: Option<IncrementalInfo>,
    /// 이 스냅샷이 요청된 증분 대신 전체 스캔으로 게시된 이유.
    pub incremental_fallback: Option<String>,
    /// 다음 증분에서 다시 읽을 열린 파일 수. 초기화에 실패하면 None이다.
    pub open_tracked: Option<u64>,
    /// 가장 최근에 완료한 전체 스캔 대조에서 USN으로 설명되지 않은 할당 증감 절댓값의 합.
    pub last_full_check_unmatched_bytes: Option<u64>,
    pub gaps: Vec<Gap>,
}

/// 완성된 불변 스냅샷에 대한 읽기 API. 모든 메서드는 I/O 대기 없이 빨라야 한다.
pub trait Index: Send + Sync {
    fn meta(&self) -> &Meta;
    /// 볼륨 루트. stat(root()).allocated는 관측한 파일의 고유 할당량이다.
    /// 볼륨 사용량은 meta의 volume_size - volume_free이며, 둘의 차이는 관측하지 못한 양이다.
    fn root(&self) -> NodeId;
    fn stat(&self, id: NodeId) -> Stat;
    fn name(&self, id: NodeId) -> &str;
    /// 전체 경로. 예: C:\\Users\\me\\file.txt
    fn path(&self, id: NodeId) -> String;
    /// 직계 자식. 순서는 보장하지 않는다.
    fn children(&self, id: NodeId) -> &[NodeId];
    /// 대소문자를 구분하지 않는다.
    fn child(&self, id: NodeId, name: &str) -> Option<NodeId>;
    /// 절대 경로를 노드로. '/'와 '\\' 모두 받고 대소문자를 구분하지 않는다.
    fn resolve(&self, path: &str) -> Option<NodeId>;
    /// 같은 file_id를 가진 모든 노드(자신 포함). links == 1이면 자신뿐이다.
    fn same_file(&self, id: NodeId) -> Vec<NodeId>;
    /// 전체 노드 수. NodeId는 0..len() 범위에서 조밀하다.
    fn len(&self) -> u32;
}
