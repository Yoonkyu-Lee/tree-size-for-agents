# 3단계: 근거 기록 + 로컬 웹 UI

## 목적
주 사용자는 여전히 에이전트다. 사람은 **에이전트의 말이 근거가 있는지, 자기 판단과 맞는지**를 화면으로 확인한다.
확인하려는 것은 "이 권고의 숫자와 전제가 어디서 나왔나"다. 에이전트가 "20 GiB를 확보할 수 있다"고 하면 사람은 해당 경로의 할당량과 회수 가능량, 빠진 범위, 당시 대상 디스크를 한 번에 대조할 수 있어야 한다.

완료 기준: 에이전트가 인용한 근거 ID를 UI에서 열면 당시의 숫자가 보이고, 그 뒤 새 스캔이 게시되거나 D: 가 분리되어도 **당시 숫자와 현재 상태가 구별되어** 보인다.

## 소유
| | 폴더 |
|---|---|
| W1 | `src/journal/`, `src/serve/`, `tests/journal_*.rs`, `tests/serve_*.rs` |
| W2 | `ui/`(index.html, app.js, style.css), cli의 evidence_id 연결과 `serve`/`journal` 명령 연결, `tests/cli_*.rs` |

## 근거 ID (W1: journal, W2: cli 연결)
- 모든 CLI 성공·오류 응답 봉투에 `"evidence_id":"ev-xxxxxx"`를 넣는다. cli는 `journal::next_id()`로 ID를 받아 봉투에 넣고, 낸 응답 그대로를 `journal::record`로 남긴다. `help`, `serve`, `journal`, `__scan`은 기록하지 않는다. UI가 서버를 통해 하는 조회도 기록하지 않는다.
- 저장: `%LOCALAPPDATA%\tsa\journal\` 아래. 최근 500건, 전체 8 MiB 한도. 여러 tsa 프로세스가 동시에 써도 깨지지 않아야 한다(추가 전용 + 잠금 또는 항목별 파일). 기록 실패는 명령을 실패시키지 않는다. 기록이 명령 지연에 더하는 시간: 5 ms 이내(실측).
- `tsa journal [--limit n]`(최근 기록 요약), `tsa journal clear`. `TSA_NO_JOURNAL=1`이면 기록하지 않고 evidence_id는 null.
- help(W2)에 한 줄: "권고를 사용자에게 전할 때 근거가 된 응답의 evidence_id를 함께 적어라. 사용자가 `tsa serve` 화면에서 대조한다."

## 서버 (W1)
`tsa serve [--port 0] [--no-open]`: 주소를 stdout에 JSON 한 줄로 내고 계속 돈다. 기본은 브라우저를 연다.
- **권한**: 서버는 일반 권한으로 돈다. 상위가 관리자 권한(High IL)이면 권한을 낮춘 자식 프로세스로 다시 실행하고, 자식의 무결성 수준이 낮아진 것을 확인한 뒤에만 포트를 연다. 낮추지 못하면 포트를 열지 않고 오류를 낸다. 스냅샷과 기록은 사용자 프로필 아래라 일반 권한으로 읽힌다(읽히지 않으면 저장 쪽 권한을 고친다). 서버는 스캔을 시작하지 못한다.
- **접근 제한**: 127.0.0.1 에만 바인드. `Host` 헤더가 정확히 `127.0.0.1:<port>` 또는 `localhost:<port>`인지, `Origin`이 있으면 자기 자신인지 검사. 모든 `/api/*`는 실행마다 새로 만든 토큰을 `Authorization: Bearer`로 요구(상수 시간 비교). 시작 URL은 `http://127.0.0.1:<port>/#<token>` 형태로, 토큰은 서버로 전송되지 않는 `#` 뒤에 둔다.
- **읽기 전용**: GET 만. 파일 내용은 제공하지 않는다(메타데이터만). 응답에 `Content-Security-Policy: default-src 'self'`, `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`.
- 외부 HTTP 프레임워크 없이 std 로 충분하면 그렇게 한다(요청 크기 상한, 연결 수 상한, 읽기 시간 제한 포함). 의존성을 넣는다면 작고 동기식인 것 하나.
- **E: 제외**: `--exclude`를 받아 모든 조회에 적용한다. 개발 중에는 항상 `--exclude E:`.

### API (W1 구현, W2 소비. 응답은 CLI와 같은 봉투)
```
GET /api/run?arg=top&arg=C:/Users&arg=-n&arg=50     허용 명령만: drives status top tree find types explain insights placement
GET /api/journal?after=<id>&limit=100               근거 기록(새 항목만). 각 항목: id, at, args, exit_code, snapshot_id, volume_guid
GET /api/evidence/<id>                              한 항목 전체(당시 response 포함) + "now": 그 스냅샷이 아직 열리는지, 현재 최신 snapshot_id, 볼륨이 연결돼 있는지
GET /                                                ui/ 의 정적 파일
```
### API 응답 형태 (W1 확정, 2026-12-09)
- `GET /api/journal` → `{"ok":true,"data":{"entries":[{id, at, args, exit_code, snapshot_id, volume_guid}]}}`
- `GET /api/evidence/<id>` → `{"ok":true,"data":{id, at, args, exit_code, snapshot_id, volume_guid, "response":<당시 응답 JSON 객체>, "now":{snapshot_available, latest_snapshot_id, volume_connected}}}`. 스냅샷이나 볼륨과 무관한 근거는 now의 해당 값이 null, 열 수 없거나 분리됐으면 false.
- `tsa serve` 시작 출력: `{"ok":true,"url":"http://127.0.0.1:<port>/#<token>"}`
- 오류는 CLI와 같은 오류 봉투와 알맞은 HTTP 상태 코드(401 토큰, 403 Host/Origin, 404 없는 ID, 405 GET 외).

`/api/run`은 cli의 조회 실행 함수를 그대로 부른다(같은 인자 해석, 같은 출력). 필요한 공개 함수는 W2가 cli에 둔다: `pub fn run_readonly(args: &[String], exclude: &[String]) -> (i32, Vec<u8>)`(기록하지 않음, 허용 명령 밖이면 BAD_ARGS). UI용으로 `--max-bytes` 상한은 256 KiB까지 허용한다.

## 화면 (W2, 한국어 UI, JSON 필드와 규칙 ID는 그대로 표시)
빌드 도구와 외부 라이브러리 없이 세 파일. 경로, 파일명, 명령은 반드시 텍스트로 렌더링한다(`textContent`. innerHTML 에 데이터를 넣지 않는다). 토큰은 시작할 때 주소의 `#`에서 읽어 메모리에 두고 주소에서 지운다.
1. **상단**: 드라이브(매체, 탈착, 여유, 상태)와 스캔 상태. 1~2초 폴링. 스냅샷 시각과 나이, unobserved, gaps 수.
2. **근거 기록**(왼쪽 또는 첫 화면): 에이전트가 실행한 명령이 시간순으로 실시간 추가된다. 각 줄: 시각, 명령, 근거 ID, 요약 한 줄(예: "insights C:\\ → 198 GB 회수 가능, 12 finding"). 근거 ID로 검색·바로 열기.
3. **근거 상세**: 한 기록을 열면 당시 응답을 사람이 읽는 표로(항목별 경로, 할당량, 회수 가능량, 누락 표시, 근거 필드, 명령, 질문). placement면 당시 대상 볼륨의 GUID와 여유 공간. 상단에 **"당시" 대 "현재"** 띠: 스냅샷이 바뀌었는지, 볼륨이 연결돼 있는지, 스냅샷이 만료돼 재탐색이 안 되는지. 각 경로 옆에 "현재 값으로 열기".
4. **탐색**: 정렬된 트리(TreeSize 방식). 열: 이름, 할당량(막대), 회수 가능량, 파일 수, 최근 수정, 누락. 클릭해 내려가기, 경로 이동, 정렬 기준 변경. 하드링크 때문에 자식 합이 부모를 넘는 곳은 표시. 트리맵은 하지 않는다(하드링크로 면적이 틀린 인상을 준다. 로드맵).
5. **권고**: insights 와 placement 의 현재 결과를 권고별로(정리 / 이동 / 검토 / 유지). 항목마다 근거, 명령과 실행 위치, requires_review, 질문.
- 새 스냅샷이 게시되면 화면을 자동으로 바꾸지 말고 "최신 결과 보기" 버튼을 띄운다(검토 중인 근거를 보존).
- W1의 서버를 기다리지 않도록, 실제 CLI 출력을 저장한 JSON 픽스처로 먼저 개발한다(`ui/` 밖 `tests/fixtures/`에. 실제 경로가 들어가므로 픽스처는 가짜 경로로 만든다).

## 검수 시나리오
1. 에이전트 역할로 `tsa insights C:/` 실행 → UI 근거 기록에 2초 안에 나타나고, 열면 같은 숫자.
2. 그 근거를 연 상태에서 새 스캔 게시 → 당시 숫자는 그대로, "현재" 띠가 스냅샷 변경을 표시.
3. D: 를 대상으로 한 placement 근거를 연 뒤 D: 가 없는 상황(테스트에서는 drives 를 대체) → 당시 대상 정보는 그대로, 현재는 "연결 안 됨".
4. 토큰 없는 요청, 틀린 Host, 다른 Origin, POST → 모두 거부.
5. 경로에 `<script>`가 들어간 픽스처 → 텍스트로 보인다.

## 나중에 (하지 않는다)
사용자의 동의/반대/답변을 저장해 에이전트에게 되돌려 주는 기능, 트리맵, UI에서 스캔 시작.
