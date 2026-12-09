//! 계약 파일. 같은 볼륨의 두 스냅샷 비교: "두 시점 사이에 무엇이 늘었나". 구현은 W1, cli 연결은 W2.
//! 시그니처를 바꾸려면 총괄에게 먼저 알린다.

use crate::index::Index;

mod engine;

/// 한 경로의 변화. 값은 new - old (바이트, 개수). 한쪽에만 있으면 없는 쪽을 0으로 본다.
#[derive(Clone, Debug)]
pub struct Change {
    pub path: String,
    pub is_dir: bool,
    /// 고유 할당량의 변화. 하드링크를 추가한 것만으로는 0이다.
    pub allocated_delta: i64,
    /// 이 행에 합친 파일 변화 개수. 개별 파일과 이동 행은 0이다.
    /// 집계 행의 증감은 아래 파일 전부가 아닌 이 개수의 합이다.
    pub rolled_up: u64,
    pub files_delta: i64,
    pub old_allocated: u64,
    pub new_allocated: u64,
    pub existed_before: bool,
    pub exists_now: bool,
    /// 같은 볼륨 안에서 옮겨진 것으로 판정된 경우 상대 경로(file_id가 같은 디렉터리나 파일). 순증이 아니다.
    pub moved_from: Option<String>,
    pub moved_to: Option<String>,
    /// 한쪽 스냅샷에서 해당 경로 또는 그 조상이 불완전하다.
    pub incomplete: bool,
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub old_snapshot_id: String,
    pub new_snapshot_id: String,
    pub old_observed_at: i64,
    pub new_observed_at: i64,
    /// 볼륨 여유 공간의 변화(new - old). 음수면 줄었다.
    pub free_delta: i64,
    /// 관측한 파일의 고유 할당량 변화.
    pub observed_allocated_delta: i64,
    /// 여유 공간 변화 중 관측 파일로 설명되지 않는 양: -(free_delta) - observed_allocated_delta.
    pub unexplained_delta: i64,
    /// NTFS 예약 여유의 변화. 두 스냅샷에서 계측한 경우 제공한다.
    pub reserved_free_delta: Option<i64>,
    /// 관측한 비-$DATA 메타데이터 할당량의 변화.
    pub non_data_metadata_delta: Option<i64>,
    /// 설명되지 않은 변화 중 예약 여유와 비-$DATA 할당 변화로도 설명되지 않는 양.
    pub other_unexplained_delta: Option<i64>,
    /// scope의 고유 할당량 변화. 볼륨 전체 비교에서는 None이다.
    pub scope_allocated_delta: Option<i64>,
    /// 이동으로 판정되어 순증에서 뺀 양(절댓값 합).
    pub moved_bytes: u64,
}

pub struct Options<'a> {
    /// 이 경로 아래만 본다. None이면 볼륨 전체.
    pub scope: Option<&'a str>,
    /// |allocated_delta|가 이보다 작은 항목은 내지 않는다.
    pub min_delta: u64,
    /// 늘어난 것과 줄어든 것 각각 최대 개수.
    pub limit: usize,
}

pub struct Report {
    pub summary: Summary,
    /// allocated_delta 내림차순. "가장 깊은 설명 경로"로: 부모의 증가분 대부분이 한 자식에서 왔으면 자식을 낸다.
    pub grown: Vec<Change>,
    /// allocated_delta 오름차순.
    pub shrunk: Vec<Change>,
    /// 같은 볼륨 안에서 관측된 이동. grown/shrunk의 순증과 별도로 표시한다.
    pub moved: Vec<Change>,
    /// 출력에서 생략한 증감의 개수와 합. scope 밖의 변화도 합에 포함한다.
    pub rest_count: u64,
    pub rest_delta: i64,
}

/// 두 스냅샷의 볼륨 GUID가 다르면 Err.
pub fn compare(old: &dyn Index, new: &dyn Index, options: &Options<'_>) -> Result<Report, String> {
    engine::compare(old, new, options)
}
