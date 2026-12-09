# 4단계: 스냅샷 비교 (`tsa diff`)

## 목적
"지금 무엇이 큰가"가 아니라 **"두 시점 사이에 무엇이 늘었나"**에 답한다. 이 프로젝트를 만드는 동안 C: 여유가 47 GB에서 34 GB로 줄었는데 도구로 원인을 답하지 못했다.
이 기능은 나중에 USN 증분 갱신 결과를 전체 스캔과 대조하는 검증 도구로도 쓴다.

## 소유
| | |
|---|---|
| W1 | `src/diff/`(엔진), `src/job/`의 스냅샷 보존 정책과 선택 API, `tests/diff_*.rs` |
| W2 | cli의 `diff` 명령과 help, UI의 "변화" 탭(W1 엔진이 나온 뒤), `tests/cli_*.rs` |

## W1
1. `src/diff/mod.rs`의 `compare`를 구현한다. 두 Index를 경로가 아니라 **file_id 기준**으로 맞춘다.
2. **보존 정책**: 볼륨마다 최신 2개 + "1일 전"과 "7일 전" 목표 시각에 가장 가까운 완료본을 보존한다(같은 파일이 여러 역할을 겸할 수 있다. 최대 4개, 스냅샷당 약 225 MB이므로 총량을 보고). 방금 게시한 것은 항상 보존.
3. **선택 API**(job 계약에 추가 승인): `pub fn snapshots(volume) -> Result<Vec<SnapshotInfo>, JobError>`(id, observed_at, 역할), `pub fn open(volume, snapshot_id) -> Result<Box<dyn Index>, JobError>`.
4. 성능: C: 두 스냅샷(각 약 170만 노드) 비교가 새 프로세스에서 1초 이내.

### 반드시 통과할 사례 (테스트로)
- **같은 볼륨 안의 이동**: 20 GiB 폴더를 다른 경로로 옮김 → 이전 경로 −20 GiB, 새 경로 +20 GiB 로 따로 내지 말고 moved_from/moved_to 로 묶고, 볼륨 순증 0, grown/shrunk 의 순증 목록에는 넣지 않는다(또는 moved 표시와 함께 맨 뒤). 디렉터리의 file_id 가 같으면 이동이다.
- **하드링크 추가**: 기존 파일에 링크 하나를 다른 폴더에 추가 → 고유 할당량 증가 0. 새 링크가 생긴 폴더의 allocated 는 늘어 보이지만 볼륨 순증은 0임이 Summary 에 드러난다.
- **삭제 후 같은 경로에 새 파일**(file_id 다름): 크기 차이만큼만 증감.
- **한쪽에서 INCOMPLETE 인 경로**: 그 경로의 증감은 신뢰할 수 없다고 표시(Change 에 필드가 필요하면 추가를 제안).
- **볼륨 GUID 가 다른 두 스냅샷**: 오류.
- 여유 공간 변화 = −(관측 증감) − (설명되지 않은 증감) 이 Summary 에서 맞는다. accounting 이 있으면 예약 여유와 메타데이터 변화를 설명에 포함한다(필드 추가를 제안해도 된다).

## W2
`tsa diff [path] [--from <snapshot_id|1d|7d|previous>] [--to <snapshot_id|latest>] [--min-delta 100MB] [-n 15]`. 기본은 previous → latest.
출력: summary(두 시각과 간격, 여유 공간 증감, 관측 증감, 설명되지 않은 양, 이동으로 판정된 양), grown, shrunk, rest. 기준 스냅샷이 없으면 `NO_BASELINE` 오류와 hint("보존된 스냅샷: ..., 다음 비교는 다음 스캔 이후 가능").
`tsa status`에 보존된 스냅샷 목록(id, 시각, 역할)을 싣는다. help 흐름에 "용량이 왜 줄었는지 물으면 diff"를 추가.
UI: "변화" 탭(늘어난 것 / 줄어든 것 표, 기준 시점 선택).

## 한계 (출력에 명시)
47 GB였던 시점의 스냅샷이 없으면 그 변화는 소급해 설명할 수 없다. diff 는 보존된 두 시점 사이만 답한다.
