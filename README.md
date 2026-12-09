# tree-size-for-agents (`tsa`)

LLM 에이전트가 디스크 용량을 기다리지 않고 조회하고, 용량 패턴에서 정리 액션을 제안할 근거를 얻는 Windows용 CLI.
스캔은 백그라운드에서 한 번 돌고, 결과는 스냅샷으로 남아 이후 질의는 즉시 끝난다. 도구 자체는 아무것도 지우지 않는다.

```
tree-size-for-agents/
├─ AGENTS.md        개발 지침 (역할, 작업 흐름, 구조와 문서 규칙)
├─ Cargo.toml       단일 크레이트 tsa
├─ src/
│  ├─ main.rs       cli::run() 호출만
│  ├─ scan/         볼륨 읽기. mft(직접 읽기)와 dir(디렉터리 일괄 열거) 백엔드
│  ├─ index/        스냅샷 포맷과 읽기 API. mod.rs가 scan과 질의 쪽 사이의 계약
│  ├─ job/          백그라운드 스캔 수명주기: 시작, 상태, 스냅샷 게시와 열기
│  ├─ query/        top, tree, find, types, explain
│  ├─ diff/         두 스냅샷 비교: 무엇이 늘고 줄었나 (이동과 하드링크는 순증이 아님)
│  ├─ drives/       저장 장치 목록: SSD/HDD, 연결 방식, 탈착 여부, 여유 공간
│  ├─ placement/    저장 구조조정: 무엇을 SSD에 두고 무엇을 옮길지의 작업 단위
│  ├─ journal/      근거 기록: CLI 호출과 당시 응답, evidence_id
│  ├─ serve/        사람용 로컬 읽기 전용 웹 서버 (같은 조회 함수를 호출)
│  ├─ mcp/          에이전트용 MCP 서버 (stdio, CLI 와 같은 봉투와 근거 기록)
│  ├─ insights/     규칙 엔진: 패턴 -> 추천 액션과 근거
│  └─ cli/          인자 해석, JSON 출력 봉투, 오류 코드
├─ ui/              웹 화면 정적 파일 3개 (바이너리에 내장, 빌드 도구 없음)
├─ rules/           내장 규칙 데이터 (범주별 TOML 1개, 바이너리에 포함)
├─ tests/           통합 테스트와 픽스처
├─ docs/
│  ├─ domain.md     도메인 지식 (용량 집계 의미, NTFS 사실)
│  └─ roadmap.md    로드맵
├─ reversing/       TreeSize 기법 분석. findings.md만 커밋, artifacts/는 로컬 전용
└─ work/            워커 배분용 명세 (사용자용 아님)
```

빌드: `cargo build --release` → `target/release/tsa.exe`. 스캔은 관리자 권한이 필요하다.
