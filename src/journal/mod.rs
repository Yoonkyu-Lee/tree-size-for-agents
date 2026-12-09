//! 계약 파일. 근거 기록: CLI 호출과 그때 도구가 준 응답을 남겨, 사람이 UI에서 "그 숫자가 어디서 나왔나"를 대조한다.
//! 구현은 W1. cli(W2)는 응답을 낼 때 record를 부르고 반환된 ID를 봉투의 evidence_id에 싣는다.
//! 시그니처를 바꾸려면 총괄에게 먼저 알린다.

#[derive(Clone, Debug)]
pub struct Entry {
    /// 짧고 사람이 옮겨 적을 수 있는 ID. 예: "ev-7k2m9q".
    pub id: String,
    /// 유닉스 초(UTC).
    pub at: i64,
    /// 실행된 명령 인자(프로그램 이름 제외).
    pub args: Vec<String>,
    pub exit_code: i32,
    /// 응답이 근거로 삼은 스냅샷. 스냅샷이 없는 명령(drives 등)은 빈 문자열.
    pub snapshot_id: String,
    pub volume_guid: String,
    /// 도구가 낸 응답 JSON 그대로(evidence_id 필드 제외). 스냅샷이 지워진 뒤에도 당시 숫자가 남는다.
    pub response: String,
}

/// 다음 응답에 쓸 ID를 만든다. cli가 봉투에 넣은 뒤 같은 ID로 record를 부른다.
pub fn next_id() -> String {
    todo!("W1")
}

/// 기록을 추가한다. 실패해도 명령은 성공해야 하므로 오류를 돌려주지 않는다(조용히 건너뛴다).
/// 보존 한도(최근 500건, 전체 8 MiB)를 넘으면 오래된 것부터 버린다.
pub fn record(_entry: &Entry) {
    todo!("W1")
}

/// after 다음의 기록을 오래된 순으로. after가 None이면 최근 limit건.
pub fn list(_after: Option<&str>, _limit: usize) -> Vec<Entry> {
    todo!("W1")
}

pub fn get(_id: &str) -> Option<Entry> {
    todo!("W1")
}

/// 기록을 모두 지운다(`tsa journal clear`).
pub fn clear() -> Result<(), String> {
    todo!("W1")
}
