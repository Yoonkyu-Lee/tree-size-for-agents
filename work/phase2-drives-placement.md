# 2단계: drives (W1) + placement (W2)

1단계 작업을 끝내고 보고한 뒤에 시작한다. `work/contract.md`의 규칙은 그대로다. 도구는 계속 읽기 전용이다.

## 목적
에이전트가 사용자에게 "무엇을 SSD에 두고, 무엇을 다른 디스크로 옮기고, 무엇을 정리할지" 저장 구조조정을 제안할 수 있게 한다.
도구는 저장물의 특성과 근거, 실행 가능한 작업 단위를 낸다. 폴더 이름 짓기나 사용자의 작업 방식에 맞춘 최종 배치안은 LLM이 만든다.
도구에 정리정돈 취향을 내장하지 않는다. 관찰을 낸다.

이 PC: C: = NVMe SSD 464 GB(90% 사용). D:(8 TB, 거의 빔)는 **USB 외장 HDD**다. 실험 대상은 C:와 D:뿐이다.

**E: 는 실험 대상이 아니다(사용자 지시). E: 의 파일과 폴더를 열거하거나 읽거나 스캔하지 않는다.** `drives`가 볼륨 수준 정보(문자, 크기, 장치 속성)를 보여 주는 것은 괜찮다. 테스트와 실측, placement 대상에서는 E: 를 뺀다. 이를 위해 cli에 `--exclude E:`(drives, placement 공통, 여러 개 가능)를 두고 개발 중에는 항상 붙인다.
그래서 첫 기준은 "외장 디스크를 뽑은 상태에서도 일할 수 있는가"다.

## 소유
| | 폴더 |
|---|---|
| W1 | `src/drives/`, `tests/drives_*.rs` |
| W2 | `src/placement/`, `rules/`의 relocation 항목, cli의 `drives`/`placement` 명령, `tests/placement_*.rs` |

## W1: drives
- `src/drives/mod.rs`의 `list()`를 구현한다. 매체 종류와 버스는 스토리지 속성 질의(IOCTL_STORAGE_QUERY_PROPERTY의 seek penalty, 어댑터/장치 디스크립터)로 얻는다. 외부 프로세스(PowerShell, wmic)를 띄우지 않는다. 판별하지 못하면 Unknown.
- 한 볼륨이 여러 디스크에 걸친 경우 등 판별이 애매하면 Unknown으로 둔다. 추측하지 않는다.
- 이 PC의 기대값: C: Ssd/NVMe/detachable=false/system=true, D: Hdd/USB/detachable=true. `#[ignore]` 테스트로 확인한다.
- D: 도 스캔되는지 확인한다(거의 비어 있다). E: 는 스캔하지 않는다.
- 장치 정보(CrystalDiskInfo가 보여 주는 종류): model, firmware, rotation_rpm, trim, 그리고 `Health`(NVMe는 SMART/Health 로그 페이지, SATA와 USB는 SMART 속성. USB 브리지는 SAT 패스스루가 될 때만). 읽지 못하는 값은 None이며 추측하지 않는다. 일련번호는 수집하지 않는다. 이 절의 질의는 읽기 전용 명령만 쓴다(장치 설정을 바꾸는 명령, 자가 진단 시작 금지).
- 도구는 장치가 보고한 사실만 낸다. "SMR이라 대량 쓰기에 부적합" 같은 해석은 장치가 직접 보고하지 않는 한 넣지 않는다. 그 판단은 model 문자열을 본 LLM의 몫이다.

## W2: placement
CLI: `tsa drives`, `tsa placement [path] [--min-size 1GB] [--target D:]`. 봉투와 예산 규칙은 기존과 같다.
테스트는 `Vec<Drive>`를 직접 만들어 넣는다(W1을 기다리지 않는다). 로직은 `(&dyn Index, &[Drive])`를 받는다.

### 출력은 폴더별 점수가 아니라 작업 단위다
```
{id, subject:{path 또는 묶음, allocated, files, newest, age_days},
 profile:{kind, io:"random"|"sequential"|"unknown", churn:{...관측값}, regenerable, needs_always_available:bool+이유},
 recommendation:"keep_on_ssd"|"move"|"archive_copy"|"cleanup"|"review",
 alternatives:[같은 대상의 다른 선택지. 예: cleanup 대신 move],
 question: review일 때 판단을 바꿀 질문 하나,
 frees_on_source, needs_on_target,
 target:{letter, volume_guid, free, detachable} 또는 null,
 method:{id, steps:[{do, command?, verify?}], undo:[...], preconditions:[...]},
 evidence:{...}, confidence:"observed"|"inferred"}
```
- 한 바이트는 한 작업에만 속한다. 같은 대상의 cleanup과 move는 `alternatives`로 묶고 예상 확보량 합계에는 한 번만 센다. 합계(`total_frees`)를 낸다.
- 규칙에 안 걸리는 큰 덩어리는 버리지 말고 `review`로 낸다.

### 판정
- **확장자와 수정 시각만으로 move를 확정하지 않는다.** 영상 원본도 편집 중이면 SSD에 둘 이유가 있고, 오래된 DB도 매일 읽힐 수 있다. 확신할 근거가 없으면 `review`와 질문 하나를 낸다. 질문은 폴더 단위로 한 번에 답할 수 있어야 한다. 예: "이 폴더는 편집 중인 원본입니까, 완성본입니까?"
- `keep_on_ssd`: Windows와 부팅·서비스 의존 항목, 설치된 프로그램, 최근 변경이 있는 프로젝트와 빌드 트리, DB, VM/WSL 디스크, 랜덤 I/O에 민감한 것.
- 대상이 detachable이면: 상시 필요한 것(`needs_always_available`)은 move 후보에서 뺀다. 프로그램, 패키지 캐시, 진행 중 프로젝트가 해당한다. 완성된 미디어, 오래 안 바뀐 프로젝트, 설치 파일과 압축 파일, 백업이 후보다.
- `archive_copy`의 기본은 검증 가능한 복사다. 압축은 줄어들 근거(이미 압축된 형식이 아님)가 있을 때만 단계에 넣는다. 원본 삭제는 복사 검증 뒤의 별도 단계로 표시한다.
- 대상 선택: `--target`이 없으면 여유가 충분한 비시스템 볼륨을 후보로 나열하고 이유를 붙인다. 비어 있지 않은 대상은 "기존 용도 확인 필요"를 precondition에 넣는다. `--exclude`로 뺀 볼륨은 후보에 넣지 않는다.
- 대상의 장치 정보를 작업에 싣는다(`target.model`, `media`, `bus`, `health`). health.ok가 false이거나 불량 섹터가 있으면 그 대상으로의 move/archive_copy는 `blocked`와 이유를 낸다.
- `steps`의 첫 단계는 항상 대상 볼륨 GUID와 여유 공간 재확인이다. 문자는 재연결 때 바뀔 수 있다. 대상이 지금 연결되어 있지 않으면 그 작업은 `blocked`로 표시하고 실행 가능하다고 하지 않는다.

### 이동 방법 (rules의 relocation 항목)
- 앱이 지원하는 공식 재배치를 우선한다. 알려진 폴더(Downloads, Videos, Pictures, Documents)의 위치 변경, Steam 등 런처의 라이브러리 폴더, WSL export/import, 환경 변수(CARGO_HOME, npm/pip/gradle/nuget 캐시 경로), 일반 폴더는 robocopy 복사와 검증. 정션은 마지막 수단이고 그렇게 표시한다.
- 방법마다 제품·버전·백엔드 조건을 적는다(예: Docker Desktop의 WSL 데이터 위치는 Desktop 설정에서 바꾼다). 조건을 확인할 수 없는 방법은 넣지 않는다. 추측으로 명령을 지어내지 않는다.

### 추가 신호
- 설치 소유권: 레지스트리 Uninstall 키의 InstallLocation을 한 번 읽어 "이 폴더는 설치된 프로그램 X의 것"을 붙인다(HKLM 64/32비트, HKCU).
- 변화량: 같은 볼륨의 스냅샷이 두 개 있으면 대상의 용량·파일 수 변화를 `churn`에 넣는다(W1의 스냅샷 2개 보존을 쓴다. 없으면 생략).
- Prefetch, 최근 실행 기록, atime은 쓰지 않는다.

### 구조 관찰 (`observations` 절, 판단 없이 사실만)
- 프로젝트 마커(Cargo.toml, package.json, .git 등)가 있는 위치들과 각 용량: "프로젝트가 N개 위치에 흩어져 있다"를 LLM이 말할 수 있게.
- 사용자 프로필 루트와 드라이브 루트의 비표준 대용량 폴더.
- 같은 종류 도구의 여러 설치 위치나 여러 버전(예: 툴체인, 런타임).
- Downloads에 오래 머문 대용량 파일.
점수나 "위반" 판정은 붙이지 않는다.

### 검수 시나리오 (테스트로)
1. D: 연결: move 작업이 실행 가능으로 나온다.
2. D: 분리: 같은 작업이 blocked.
3. D: 문자에 다른 volume_guid: 이전 계획(커서나 저장된 작업 id)을 실행 가능으로 표시하지 않는다.
