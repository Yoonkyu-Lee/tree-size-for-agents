# 로드맵

## v1 (진행 중)
- dir, mft 두 백엔드로 C: 스캔. 실측으로 기본 백엔드 결정
- 백그라운드 스캔, 스냅샷 게시, 즉시 재조회
- 질의: top, tree, find, types, explain
- insights: 개발 캐시(Rust, Node, Python 등), Windows, 브라우저, 컨테이너와 WSL, 다운로드와 설치 파일
- 고정된 JSON 계약과 오류 코드
- drives와 placement: SSD/HDD 계층 권고, 이동 방법과 되돌리기, 구조 관찰
- 근거 기록(evidence_id)과 로컬 웹 UI: 사람이 에이전트의 근거를 실시간으로 대조

## v2
- 스냅샷 비교 `tsa diff`와 기준 스냅샷 보존(1일, 7일) — 진행 중
- USN 저널로 스냅샷 증분 갱신 — 진행 중 (검증 전까지 `--incremental`로만)
- MCP stdio 어댑터 (같은 질의 API 사용)
- UI에서 사용자의 동의/반대/질문 답변을 저장해 에이전트에게 전달
- 트리맵

## 나중에
- 중복 파일 탐지
- 사용자 정의 규칙 폴더
- 비NTFS 볼륨과 네트워크 경로
