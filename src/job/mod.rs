//! 계약 파일. 스캔 수명주기(백그라운드 실행, 상태, 스냅샷 게시와 열기).
//! cli는 이 함수들만 호출한다. 시그니처를 바꾸려면 총괄에게 먼저 알린다.

use crate::index::Index;
#[cfg(windows)]
mod lifecycle;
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
pub fn start(_volume: &str, _backend: Backend) -> Result<Ticket, JobError> {
    #[cfg(windows)]
    return lifecycle::start(_volume, _backend);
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
