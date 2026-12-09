# 공통 계약 (W1, W2 모두 읽는다)

## 규칙
- AGENTS.md를 따른다. 문서를 새로 만들지 않는다. 설명은 코드 구조와 짧은 주석으로 한다.
- **E: 는 열람 금지다(사용자 지시).** E: 의 파일과 폴더를 열거, 읽기, 스캔하지 않는다. 명령과 테스트에서 E: 를 대상으로 삼지 않는다.
- **C: 와 D: 는 읽기 전용이다.** 리포 폴더와 `%LOCALAPPDATA%\tsa\` 밖에는 쓰거나 지우지 않는다. 모두 관리자 권한으로 실행 중이므로 실수를 권한이 막아주지 않는다. 테스트용 파일은 리포의 `target/` 아래나 임시 폴더에 만든다.
- 소유 폴더 밖의 파일은 고치지 않는다. `Cargo.toml`은 둘 다 `cargo add`로만 의존성을 추가한다(직접 편집 전 다시 읽기). `src/lib.rs`, `src/main.rs`는 고치지 않는다.
- 계약 파일 `src/index/mod.rs`, `src/job/mod.rs`의 시그니처는 고정이다. 바꿔야 하면 멈추고 총괄에게 이유를 보고한다. W1은 본문(todo!)과 같은 폴더의 다른 파일을 채운다.
- git commit은 하지 않는다. 같은 작업 트리에서 둘이 동시에 일한다. `cargo build`가 상대의 미완성 코드로 깨질 수 있으니, 자기 모듈 테스트는 `cargo test <모듈경로>`로 돌리고 상대 영역의 컴파일 오류는 고치지 말고 보고한다.
- 끝나면 보고: 한 일, 실측 수치, 계약에서 벗어난 점, 남은 문제. 검증하지 못한 것은 못 했다고 쓴다.

## 소유
| | 폴더 |
|---|---|
| W1 | `src/scan/`, `src/index/`, `src/job/`, `tests/scan_*.rs`, `tests/index_*.rs` |
| W2 | `src/query/`, `src/insights/`, `src/cli/`, `rules/`, `tests/query_*.rs`, `tests/insights_*.rs`, `tests/cli_*.rs` |

## 용량 집계 의미
`src/index/mod.rs`의 `Stat` 주석이 원본이다. 요점:
- 디렉터리의 allocated는 하위의 고유 file_id를 한 번씩만 센다.
- reclaimable은 모든 링크가 그 하위 안에 있는 파일만 센다.
- Link 노드(재분석 태그가 정션, 심볼릭 링크, 마운트 지점인 것만)는 따라가지 않는다. 그 밖의 재분석 항목은 File/Dir로 두고 관측 할당량을 보존한다.
- `links`는 확인된 전체 링크 수이고 0은 미확인이다. 미확인이거나 관측 경로 수와 다르면 reclaimable은 0(하한)이다.
- allocated는 두 백엔드 모두 파일의 모든 `$DATA` 스트림(대체 스트림 포함) 할당량의 합이다.
- 볼륨 인자는 검증해 `C` 같은 단일 저장 키로 바꾼다. 쓰기와 삭제는 `%LOCALAPPDATA%\tsa\<키>\` 아래로 확인된 경로에만 한다. 인자를 경로에 그대로 붙이지 않는다.

### 공통 픽스처 "hardlink-pair" (양쪽 테스트의 기준)
```
R\a\big.bin   (1 MiB 할당, file_id=X, links=2)
R\b\big.bin   (같은 file_id=X)
R\b\own.bin   (4 KiB 할당, links=1)
```
기대값: R.allocated = 1 MiB + 4 KiB. a.allocated = 1 MiB, a.reclaimable = 0. b.allocated = 1 MiB + 4 KiB, b.reclaimable = 4 KiB. R.reclaimable = 1 MiB + 4 KiB. `same_file(a\big.bin)`은 두 노드. 두 경로 모두 resolve된다.

W1은 `tsa::index`에 테스트와 W2가 쓸 메모리 빌더를 공개한다(아래 W1 명세 1번). W2는 그 빌더로 픽스처를 만든다.

## CLI 계약 (W2 구현, 모든 출력은 stdout의 JSON 한 덩어리)
```
tsa scan <volume> [--backend auto|mft|dir] [--wait]   스캔 시작 후 즉시 반환. --wait는 끝까지 대기
tsa status [volume]                                   진행률과 조회 가능한 스냅샷
tsa top [path] [-n 20] [--by allocated|reclaimable|files] [--kind dir|file|any]   직계 자식 상위 N
tsa tree [path] [--depth 2] [--min-size 100MB]        큰 가지만 남긴 트리
tsa find [path] [--min-size] [--older-than 90d] [--newer-than] [--ext a,b] [--name glob] [--kind]   하위 전체 검색
tsa types [path] [-n 20]                              확장자별 합계
tsa explain <path>                                    한 경로의 Stat, 상위 경로 비중, 하드링크 경로, 걸리는 규칙
tsa insights [path] [--category c] [--min-size 100MB] 패턴 -> 추천 액션
```
공통 옵션: `--volume C:`(기본 C:), `--max-bytes 6000`(출력 상한), `--cursor <c>`, `--pretty`.

성공 봉투:
```json
{"ok":true,
 "snapshot":{"id":"...","volume":"C:","observed_at":"2026-12-09T01:00:00Z","age_s":120,"backend":"mft",
             "refreshing":false,"gaps":{"count":3,"sample":[{"path":"...","reason":"access_denied"}]}},
 "data":{...},
 "rest":{"count":41,"allocated":123456},
 "truncated":true,"next_cursor":"..."}
```
- 목록은 항상 상위 N개와 `rest`(생략한 행의 개수와 그 행들의 allocated 합)를 함께 낸다. 하드링크 때문에 표시 행과 `rest`의 합은 부모의 allocated보다 클 수 있다(픽스처에서 a+b = 2 MiB + 4 KiB, R = 1 MiB + 4 KiB). 부모 값을 함께 내고, 다르면 `"shared_by_hardlinks":true`를 표시한다.
- 루트 allocated는 관측한 파일의 고유 할당량이다. 볼륨 사용량은 `volume_size - volume_free`이고, 봉투의 snapshot에 `volume_used`와 `unobserved`(둘의 차이)를 넣는다.
- 출력이 `--max-bytes`를 넘으면 항목을 줄이고 `truncated`와 `next_cursor`를 준다. 커서는 같은 snapshot_id에서만 유효하다(다르면 CURSOR_STALE).
- `--max-bytes`의 최소값은 1024이고 그 미만은 BAD_ARGS다. 성공 페이지의 `next_cursor`는 반드시 전진한다. 항목 하나도 담지 못하면 필요한 최소 바이트를 알려 주는 BAD_ARGS를 낸다. 오류 봉투는 예산의 예외다.
- 크기는 바이트 정수와 사람이 읽는 문자열을 둘 다 낸다: `"allocated":1073741824,"allocated_h":"1.0 GB"`.
- 시각은 ISO 8601 UTC와 `age_days`.
- 조회 범위에 INCOMPLETE 플래그가 있으면 해당 항목에 `"incomplete":true`.

오류 봉투: `{"ok":false,"error":{"code":"...","message":"...","hint":"다음에 할 일"}}`, 종료 코드 1(인자 오류는 2).
코드: `NO_SNAPSHOT`(hint: tsa scan), `NOT_ELEVATED`, `VOLUME_NOT_FOUND`, `PATH_NOT_FOUND`, `BAD_ARGS`, `CURSOR_STALE`, `SCAN_FAILED`, `INTERNAL`.

## 성능 목표 (C:, 릴리스 빌드, 각자 실측해 보고)
- `scan` 반환: 200 ms 이내. 스냅샷 게시까지: 목표 60초 이내.
- 새 프로세스에서 `top`: 150 ms 이내. `insights`: 1초 이내.
