# W2: query + insights + cli

먼저 `AGENTS.md`, `work/contract.md`, `src/index/mod.rs`, `src/job/mod.rs`를 읽는다.
모든 로직은 `&dyn Index`만 받는다. W1의 빌더가 나오기 전에는 2번(규칙 데이터)과 cli 인자 해석, 출력 봉투부터 한다. 빌더가 나오면 총괄이 알린다. 그 전에 테스트가 필요하면 `tests/` 안에 `Index`를 구현한 최소 가짜를 두고 나중에 빌더로 바꾼다.

## 1. cli
- `work/contract.md`의 CLI 계약 그대로. `cli::run() -> i32`. `__scan`은 `job::run_worker`로 넘긴다.
- 출력 예산: `--max-bytes`를 실제 직렬화 길이로 지킨다. 넘으면 항목을 줄이고 `rest`, `truncated`, `next_cursor`를 맞춘다. 커서는 snapshot_id와 위치를 담는다.
- 경로 인자는 상대 경로, '/', 끝의 '\\', 대소문자 차이를 모두 받는다. 없는 경로는 PATH_NOT_FOUND에 가장 가까운 존재하는 상위 경로를 hint로 준다.
- 패닉은 잡아서 INTERNAL 봉투로 낸다.

## 2. rules/ (데이터)와 insights (엔진)
목표: 삭제 목록이 아니라 **"무엇이 왜 용량을 차지하는가 → 권장 액션"**. LLM이 이 출력만 보고 사용자에게 제안을 쓸 수 있어야 한다.

- `rules/<범주>.toml` 한 파일에 여러 규칙. `include_str!`로 바이너리에 포함. 범주: `rust`, `node`, `python`, `jvm-dotnet-go`(gradle, maven, nuget, go mod 캐시), `dev-tools`(IDE 캐시, 패키지 매니저 전역 캐시, Docker, WSL vhdx, Android/에뮬레이터), `windows`(Temp, 업데이트 잔여물, WinSxS, hiberfil/pagefile, 휴지통, 덤프, 이전 Windows), `browsers`, `apps`(메신저, 게임 런처, 클라우드 동기화 캐시), `user-files`(Downloads의 오래된 설치 파일과 압축 파일, 큰 미디어).
- 규칙 데이터가 표현하는 것: 식별자, 매칭(디렉터리 이름, 형제 마커 파일 예: `target` 옆의 `Cargo.toml`, 알려진 절대 경로 패턴과 환경 변수 확장, 확장자), 최소 크기, 재생성 가능성(`regenerable`: 자동 재생성 / 재다운로드 필요 / 불가), 위험도(`safe` / `review` / `caution`), 액션(id, 명령 템플릿 예: `cargo clean`, 실행 위치 cwd, 설명), 잃는 것(예: "다음 빌드가 처음부터 다시 돈다").
- 엔진(코드)이 하는 것: 매칭, 같은 규칙의 여러 위치 묶기, 규칙 간 중첩 제거(한 바이트는 한 finding에만), reclaimable 기준 합산, 근거 계산.
- finding 형태: `{rule, category, title, total_reclaimable(+_h), count, regenerable, risk, action:{id, command, cwd 목록 또는 대표 예시, note}, evidence:{...}, locations:[상위 몇 개 {path, reclaimable, newest, age_days}], rest}`. reclaimable 내림차순.
- **시각의 정직성**: 관측값과 추정을 구분한다. 예: Rust는 `evidence.source_last_modified`(target 밖 형제 소스의 newest)와 `evidence.artifacts_last_written`(target 안의 newest)을 따로 낸다. "마지막 사용"이라고 부르지 않는다. 필드 이름에 관측 대상을 그대로 쓴다.
- 워크스페이스 단위 묶기: 한 저장소 아래 여러 `target`/`node_modules`가 있으면 프로젝트 루트로 묶는다.
- 규칙에 안 걸린 큰 덩어리도 놓치지 않는다: insights 끝에 `unexplained`(규칙이 설명하지 못한 상위 디렉터리 몇 개)를 넣어 LLM이 `top`/`explain`으로 더 파고들 단서를 준다.
- 규칙을 쓸 때 추측으로 경로를 지어내지 않는다. 이 PC의 실제 C:를 읽기 전용으로 살펴보고(관리자 권한 있음) 존재를 확인한 패턴과 널리 알려진 표준 경로만 넣는다.

## 3. query
- top, tree, find, types, explain. 전체 순회가 필요한 find/types도 190만 노드에서 목표 지연 안에 들어야 한다.
- `explain`: Stat 전체, 볼륨과 부모 대비 비중, allocated와 reclaimable이 다르면 그 이유(밖에 남는 하드링크 경로 예시), 걸리는 규칙.

## 4. 테스트
- hardlink-pair 픽스처로 top/explain의 allocated, reclaimable, rest 합계를 검증한다.
- 규칙별 최소 픽스처(예: Cargo.toml + target, 마커 없는 target은 불일치).
- 출력 예산: 큰 픽스처에서 `--max-bytes`를 지키고 커서로 이어 받은 결과를 합치면 전체와 같다.
- W1의 스냅샷이 준비되면 실제 C:에서 각 명령을 새 프로세스로 실행해 지연과 출력을 확인하고, insights 결과가 그럴듯한지 직접 읽어 본다.
