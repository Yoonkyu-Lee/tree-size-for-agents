# W1: scan + index + job

먼저 `AGENTS.md`, `work/contract.md`, `src/index/mod.rs`, `src/job/mod.rs`를 읽는다. 순서대로 진행한다.

## 1. index 메모리 빌더와 집계 (가장 먼저. W2가 이것을 기다린다)
- `src/index/`에 빌더를 만든다: 항목(부모 참조, 이름, 종류, 플래그, logical, allocated, 시각, file_id, links)을 임의 순서로 받아 `Index`를 구현하는 불변 구조를 만든다.
- 디렉터리 집계(allocated 고유 합, reclaimable, files, dirs, newest)를 계산한다. 하드링크는 "모든 링크의 최소 공통 조상" 방식으로 전체 노드에 대해 선형에 가깝게 처리한다. WinSxS처럼 링크가 수십만 개여도 느려지지 않아야 한다.
- 스캔에 링크 일부가 보이지 않는 파일(links > 관측된 경로 수)은 reclaimable 0.
- `pub`으로 노출해 W2가 테스트 픽스처를 만들 수 있게 한다. hardlink-pair 픽스처 테스트를 통과시킨다.
- **여기까지 끝나면 `cargo check`가 통과하는 상태에서 총괄에게 빌더 사용법 5줄 이내로 중간 보고한다.** 이후 빌더의 공개 API는 바꾸지 않는다.

## 2. 스냅샷 파일
- 평탄한 배열 기반 바이너리 포맷(노드 배열, 자식 범위, 이름 풀, file_id 그룹, 메타). 매직과 버전 포함. 읽기는 mmap 또는 통째 읽기 중 새 프로세스 `top` 지연이 작은 쪽을 실측으로 고른다.
- 위치: `%LOCALAPPDATA%\tsa\<키>\` (키는 검증된 볼륨 문자 하나, 예: `C`). 삭제 전 대상이 이 폴더 아래인지 확인한다. 임시 파일에 쓰고 rename으로 원자적으로 게시한다. 최신 2개만 남긴다.
- `resolve`와 `child`가 큰 디렉터리에서도 빠르도록 자식을 이름순으로 정렬해 저장하는 등 방법을 정한다.

## 3. dir 백엔드 (먼저)
- `GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)`로 디렉터리 핸들당 일괄 열거. 스레드 풀로 병렬. 백업 권한(SeBackupPrivilege, FILE_FLAG_BACKUP_SEMANTICS)을 켜 접근 거부를 줄인다.
- 재분석 태그가 정션, 심볼릭 링크, 마운트 지점이면 Link로 기록하고 들어가지 않는다. 그 밖의 재분석 항목(클라우드 파일 등)은 File/Dir로 두고 관측 할당량을 보존하며, 열거를 생략한 하위는 INCOMPLETE. 읽지 못한 디렉터리는 Gap과 INCOMPLETE.
- 대체 데이터 스트림: 일괄 열거에는 스트림별 할당량이 없다. `FileStreamInfo`로 보완하되 전 파일 조회는 느리므로 비용을 실측해 방법을 정하고(예: 후보만 조회) 보고한다. 읽지 못하면 확인한 양만 하한으로 기록한다. ADS가 있는 같은 파일로 두 백엔드 값을 대조한다.
- 하드링크 수는 이 API에 없다. `links`는 확인된 전체 링크 수이고 0은 미확인이다. `FileStandardInfo.NumberOfLinks` 등으로 확인하는 비용을 실측해 방법을 정하고 보고한다. 관측 경로 수만으로 reclaimable을 확정하지 않는다(접근 거부 폴더에 다른 링크가 있을 수 있다). 미확인이면 reclaimable 0.

## 4. mft 백엔드
- `\\.\C:` 볼륨 핸들로 $MFT를 순차 읽기. FILE 레코드 fixup, 분할된 $MFT(data run), $ATTRIBUTE_LIST, 여러 $FILE_NAME(DOS 이름 제외, 하드링크는 각각 노드), 기본 $DATA의 논리/할당 크기(resident는 할당 0, 압축/sparse는 실제 할당), 재분석 태그, 삭제된 레코드와 재사용된 부모(시퀀스 번호 검증)를 처리한다.
- 대체 데이터 스트림 크기는 소유 파일의 allocated에 합산한다.
- 라이브 스캔은 started_at부터 finished_at 사이의 관측이며 모든 변경을 잡아낼 수는 없다. 재검증에서 변경을 확인한 레코드만 Gap("changed_during_scan"), fixup 실패나 참조 불일치는 Gap("corrupt_record" / "orphan")으로 따로 기록한다. 절대 패닉하지 않는다.

## 5. job
- `src/job/mod.rs`의 네 함수를 구현한다. `start`는 자기 자신을 `tsa __scan ...`으로 분리 실행(DETACHED_PROCESS, 창 없음)하고 즉시 반환한다. 상태는 `%LOCALAPPDATA%\tsa\<volume>\state.json`에 주기적으로 쓴다. 볼륨당 잠금 파일로 중복 스캔을 막고, 죽은 워커의 잠금은 PID 확인으로 회수한다.
- `open_latest`는 스캔 중에도 직전 완료 스냅샷을 연다.
- W2의 cli가 아직 없어도 검증할 수 있게 `tests/` 또는 `examples/` 없이 `cargo test`의 `#[ignore]` 테스트로 실제 C: 스캔을 돌린다(`cargo test --release -- --ignored`).

## 6. 실측과 기본값
C:에서 dir과 mft 각각: 게시까지 걸린 시간, 최대 메모리, 노드 수, 스냅샷 크기, 루트 allocated와 `볼륨 크기 - 여유 공간`의 차이, 임의 디렉터리 10개의 두 백엔드 간 allocated 차이. 차이의 원인을 설명한다. 이 수치로 Auto의 기본값을 정하고 보고한다.
