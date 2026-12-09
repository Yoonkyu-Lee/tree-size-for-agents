# Phase 6: MCP 어댑터 (`tsa mcp`)

마지막 단계다. 이것으로 프로젝트를 완결한다. 공통 규칙은 contract.md 를 따른다(C:, D: 읽기 전용, E: 접근 금지).

## 목표
에이전트가 셸 명령을 조립하지 않고 MCP 도구로 tsa 를 호출한다. 응답은 CLI 와 같은 JSON 봉투이고, 같은 근거 기록에 남아 웹 화면에서 열린다.

## 형태
- `tsa mcp`: stdio 전송의 MCP 서버. JSON-RPC 2.0. 새 의존성 없이 serde_json 으로 구현한다.
- 지원 버전을 코드에 명시한다. 현행 명세(2026-07-28: server/discover, 요청별 버전 처리)와 이전 명세(2025-11-25: initialize 뒤 notifications/initialized 는 응답 없음) 둘 다 동작해야 한다. 구현 전에 두 명세를 직접 읽는다:
  - https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning
  - https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle
- 메서드: 수명주기(initialize 또는 discover), tools/list, tools/call, ping. resources, prompts 는 없다. 모르는 메서드는 JSON-RPC 오류, 알림에는 응답하지 않는다.
- stdout 에는 프로토콜 메시지만 쓴다. 로그는 stderr.

## 도구 (CLI 와 1:1, 13개)
tsa_drives, tsa_scan, tsa_status, tsa_top, tsa_tree, tsa_find, tsa_types, tsa_explain, tsa_insights, tsa_placement, tsa_diff, tsa_journal(조회만), tsa_help(topic: 명령 이름 또는 fields).
- serve, exclude 는 노출하지 않는다.
- 입력은 typed JSON 스키마(path, n, only, item, cursor, max_bytes, from, min_delta, full 등 CLI 옵션과 같은 이름). 스키마와 CLI 파서가 어긋나지 않게 한 표에서 만든다.
- 결과: 봉투 JSON 을 text content 로. ok:false 면 isError: true.
- tsa_scan 은 scan_id 를 즉시 반환한다. wait 는 없다. 진행은 tsa_status 로 본다.
- description: help 의 한 줄 설명. 서버 instructions: "먼저 tsa_status. 스냅샷이 있으면 그대로 조회한다. 없거나 새 관측이 필요할 때만 tsa_scan. 그다음 tsa_insights, tsa_placement. 인용은 <evidence_id>#<item id>. tsa 는 분석 대상 파일을 바꾸지 않는다(스냅샷과 근거 기록만 앱 데이터에 쓴다). 사용자 승인 없이 삭제·이동하지 않는다."

## 재사용 접점 (W2)
- 지금은 근거 ID 발급·기록과 stdout 출력이 src/cli/evidence.rs 의 run 에 묶여 있다. "결과 봉투 생성 + 근거 1회 기록"을 전송과 분리한 함수로 올리고, CLI 와 MCP 가 그것을 공유한다. stdout 은 각 전송 계층이 소유한다.
- 합격 기준: MCP 응답의 evidence_id 로 웹 화면에서 같은 봉투가 열린다.
- 제외 설정은 CLI 와 동일하게 적용한다. tsa_journal 은 현재 제외 설정을 과거 기록에도 적용한다.
- 비승격으로 뜨면 scan 은 기존 규칙(NOT_ELEVATED 또는 Dir 백엔드)을 그대로 따르고, 조회는 기존 스냅샷으로 동작한다.

## 장수 프로세스 안전성 (W1)
- 스냅샷 mmap 은 캐시하지 않는다. 요청 동안만 보유한다(top 약 10 ms 이므로 충분).
- 시험: 이전 맵을 연 채 새 버전 게시 → 진행 중 조회는 이전 ID 로 완료 → 다음 조회는 새 ID → 맵 해제 뒤 다음 정리에서 구본 삭제. Windows 공유 오류로 삭제를 미루는 기존 처리(src/job/storage.rs)가 이 시험으로 검증돼야 한다.
- MCP 서버가 떠 있는 동안 CLI 스캔·증분·보존 정리가 동시에 돌아도 오류가 없어야 한다.
- 실제 클라이언트 통합 시험: stdio 로 서버를 띄워 수명주기 → tools/list → 각 도구 1회 호출하는 테스트(tests/). 실제 협상된 프로토콜 버전을 기록한다.

## 배분
| 워커 | 범위 |
|---|---|
| W2 | src/mcp/ (프로토콜, 도구 스키마, 디스패치), src/cli 의 재사용 접점 분리, help 에 mcp 한 줄, 단위 테스트 |
| W1 | 동시성 시험과 필요한 job/index 수정, stdio 통합 테스트(tests/mcp_stdio.rs), 실제 C: 에서 MCP 경유 호출 시간 측정 |

## 함께 고칠 것 (네 번째 사용성 시험, W2)
1. placement 질문 문구 오류: ".local" 항목에 "Can the 337, exe, 340 files be stored offline" 같은 깨진 문장이 나온다.
2. insights 의 large-media(23.6 GB mp4)가 placement 의 review 목록에 없다. 이동 후보로 넣거나 빠진 이유를 표시한다.
3. insights headline 의 "unexplained 213.9 GB" 와 classified_allocated 214.2 GB 가 반대말처럼 읽힌다. 이름과 문구를 구분한다.
4. recommendation: review / requires_review / cleanup_after_review 의 관계를 help fields 에 한 줄씩.
5. rest 의 모양이 명령마다 다르다(rest.unexplained, rest.work, rest.findings). 바꾸기 어렵다면 help 에 설명한다.
