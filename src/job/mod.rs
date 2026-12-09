//! 계약 파일. 스캔 수명주기(백그라운드 실행, 상태, 스냅샷 게시와 열기).
//! cli는 이 함수들만 호출한다. 시그니처를 바꾸려면 총괄에게 먼저 알린다.

use crate::index::Index;
#[cfg(all(windows, test))]
mod allocation_audit;
#[cfg(windows)]
mod full_check;
#[cfg(windows)]
mod lifecycle;
#[cfg(windows)]
mod retention;
#[cfg(windows)]
pub(crate) mod storage;
#[cfg(windows)]
mod worker_process;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// mft가 가능하면 mft, 아니면 dir.
    Auto,
    Mft,
    Dir,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanMode {
    Full,
    #[default]
    Incremental,
}

#[derive(Clone, Debug)]
pub struct Ticket {
    pub scan_id: String,
    /// 같은 볼륨의 스캔이 이미 돌고 있어 그 ID를 돌려준 경우 true.
    pub already_running: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Scanning,
    Building,
    Done,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Status {
    pub volume: String,
    pub scan_id: Option<String>,
    pub phase: Phase,
    pub backend: Option<String>,
    pub started_at: i64,
    pub elapsed_ms: u64,
    pub entries_seen: u64,
    /// 0.0..=1.0. 알 수 없으면 None.
    pub progress: Option<f32>,
    /// 지금 조회 가능한(마지막으로 게시된) 스냅샷.
    pub latest_snapshot_id: Option<String>,
    pub latest_snapshot_at: Option<i64>,
    /// 현재 게시본의 계보가 시작된 전체 스캔.
    pub base_full_snapshot_id: Option<String>,
    pub base_full_observed_at: Option<i64>,
    /// 현재 게시본까지 연속 완료한 증분 횟수. 전체 스캔은 0이다.
    pub chain_length: Option<u32>,
    /// 증분 요청이 전체 스캔으로 전환된 이유.
    pub incremental_fallback: Option<String>,
    /// 현재 게시본이 다음 증분에 넘기는 열린 파일 수.
    pub open_tracked: Option<u64>,
    /// 현재 계보에서 가장 최근에 완료한 전체 스캔 대조의 미일치 할당량.
    pub last_full_check_unmatched_bytes: Option<u64>,
}

#[derive(Debug)]
pub enum JobError {
    NotElevated,
    VolumeNotFound(String),
    VolumeExcluded(String),
    NoSnapshot(String),
    Io(String),
}

/// 분리된 백그라운드 프로세스로 스캔을 시작하고 즉시 반환한다.
pub fn start(volume: &str, backend: Backend) -> Result<Ticket, JobError> {
    start_with_mode(volume, backend, ScanMode::default())
}

/// 증분 요청을 지정한다. 기준본을 사용할 수 없으면 전체 스캔하고 이유를 status에 남긴다.
pub fn start_with_mode(
    _volume: &str,
    _backend: Backend,
    _mode: ScanMode,
) -> Result<Ticket, JobError> {
    #[cfg(windows)]
    return lifecycle::start(_volume, _backend, _mode);
    #[cfg(not(windows))]
    Err(unsupported())
}

pub fn status(_volume: &str) -> Result<Status, JobError> {
    #[cfg(windows)]
    return lifecycle::status(_volume);
    #[cfg(not(windows))]
    Err(unsupported())
}

/// 마지막으로 게시된 스냅샷을 연다. 새 스캔이 도는 중에도 직전 완료본을 돌려준다.
pub fn open_latest(_volume: &str) -> Result<Box<dyn Index>, JobError> {
    #[cfg(windows)]
    return lifecycle::open_latest(_volume);
    #[cfg(not(windows))]
    Err(unsupported())
}

/// 마지막 게시본 바로 전의 스냅샷을 연다. 이전 게시본이 없으면 None이다.
pub fn open_previous(volume: &str) -> Result<Option<Box<dyn Index>>, JobError> {
    #[cfg(windows)]
    return lifecycle::open_snapshot(volume, 1);
    #[cfg(not(windows))]
    {
        let _ = volume;
        Err(unsupported())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub id: String,
    /// 완료 시각(유닉스 초 UTC). 표시 나이는 이 시각과 현재 시각으로 계산한다.
    pub observed_at: i64,
    /// 스냅샷을 만든 백엔드.
    pub backend: String,
    /// 이 스냅샷의 파일 ID를 다른 시점의 스냅샷과 비교할 수 있다.
    pub stable_file_ids: bool,
    /// latest, previous, 1d, 7d 역할. 시간 역할은 최신 완료본과의 실제 간격으로 정한다.
    pub roles: Vec<String>,
}

/// 현재 연결된 볼륨의 보존된 완료본을 게시 순서 최신순으로 반환한다.
pub fn snapshots(_volume: &str) -> Result<Vec<SnapshotInfo>, JobError> {
    #[cfg(windows)]
    return lifecycle::snapshots(_volume);
    #[cfg(not(windows))]
    Err(unsupported())
}

/// 현재 연결된 볼륨에서 지정한 완료본을 연다. 보존본이 없으면 NoSnapshot이다.
pub fn open(_volume: &str, _snapshot_id: &str) -> Result<Box<dyn Index>, JobError> {
    #[cfg(windows)]
    return lifecycle::open(_volume, _snapshot_id);
    #[cfg(not(windows))]
    Err(unsupported())
}

/// 숨은 하위 명령 `tsa __scan ...`의 본체. cli가 인자를 그대로 넘긴다. 종료 코드를 반환한다.
pub fn run_worker(_args: &[String]) -> i32 {
    #[cfg(windows)]
    return lifecycle::run_worker(_args);
    #[cfg(not(windows))]
    1
}

#[cfg(not(windows))]
fn unsupported() -> JobError {
    JobError::Io("volume scanning requires Windows".into())
}
