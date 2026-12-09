# TreeSize 분석 결과

## 분석 대상

JAM Software의 공식 포터블 ZIP에서 `TreeSizeFree.exe` 4.8.1.610 x64를 추출했다. 실행 파일의 SHA-256은 `d72bfe9b69b656df864a9c7ca14abc8be38d4b273e5a09e5bc042eee587ecf31`이다. Windows에서 JAM Software GmbH의 Authenticode 서명을 유효로 확인했다. [공식 포터블 다운로드](https://www.jam-software.com/treesize_free/portable.shtml)

REA CLI 7.0.0으로 확인한 PE 임포트의 증거 ID는 `ev_9ec2045feb7214d3f256bae81be2107d9817c388121cf9d07f019565b7a03545`다. 아래 RVA는 같은 바이너리에서 Capstone으로 확인한 호출 위치다. 세션에 REA MCP 등록과 네이티브 디컴파일 엔진은 없었다. TreeSize 자체의 실행 관측은 미실시다.

## 1. 스캔 경로

- **MFT 볼륨과 레코드.** `CreateFileW` 호출부 `0x00825d2c`는 DOS 볼륨 장치 경로에 읽기 액세스와 읽기·쓰기 공유를 사용한다. `DeviceIoControl` 호출부 `0x021d983a`는 `FSCTL_GET_NTFS_VOLUME_DATA`를 쓴다. 같은 NTFS 모듈의 `0x021d907a`, `0x021d9628`에는 `FSCTL_GET_NTFS_FILE_RECORD` 호출이 있다.
- **분할된 MFT.** `0x021d9230`은 볼륨 경로에 `$MFT`를 붙여 핸들을 열고, `0x021d9383`은 이 핸들에 시작 VCN 0으로 `FSCTL_GET_RETRIEVAL_POINTERS`를 호출한다. `ERROR_MORE_DATA`이면 출력 버퍼를 두 배로 늘려 재시도한다. [Microsoft extent 조회 명세](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_get_retrieval_pointers)
- **겹쳐 읽는 버퍼.** MFT 열거기 초기화부 `0x0222eca5`가 `FILE_FLAG_OVERLAPPED`를 넘긴다. `0x0222df16`의 `ReadFile`에는 장치 오프셋이 들어 있는 `OVERLAPPED`가 전달되며 `ERROR_IO_PENDING`을 정상 처리한다. `0x0222e0fb`에서 버퍼를 256 KiB로 잡고 `0x0222e6ea`에서 extent의 남은 바이트에 맞춰 길이를 줄인다. `0x0222eccd`에서 설정값을 2–4개로 제한한 뒤, 작은 범위는 총 레코드 바이트에 따라 버퍼 수를 더 줄인다. 실제 동시 I/O 요청 수와 처리 시간은 미측정이다.
- **디렉터리 열거.** `NtQueryDirectoryFile` 호출부 `0x00821d94`는 64 KiB, `FileFullDirectoryInformation`, `ReturnSingleEntry=false`를 쓴다. 호출자 `0x00821e32`와 `0x00821e5f`가 첫 호출과 후속 호출의 재시작 값을 구분한다. 별도의 이름 조회인 `0x00e2e8e9`는 `NtQueryDirectoryFileEx`에 632바이트, `FileIdBothDirectoryInformation`, `SL_RETURN_SINGLE_ENTRY`를 전달한다. 공급사는 MFT에 접근할 수 없거나 네트워크 볼륨인 경우 두 스레드로 스캔한다고 설명한다. 비관리자 실행에서 경로가 전환되는 조건은 미확인이다. [Windows 정보 클래스 및 플래그](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntquerydirectoryfileex), [TreeSize 기능 설명](https://www.jam-software.com/treesize/features.shtml)

## 2. 용량 집계

- 파일 단위 헬퍼에서 `GetCompressedFileSizeW`(`0x00e2be8c`), `FindFirstStreamW`(`0x00e2b2a4`), `FSCTL_GET_REPARSE_POINT`(`0x00e2fed5`)를 확인했다. 디렉터리 열거부 `0x00821f14`는 데이터 접근 시 호출하는 속성을 내부의 오프라인 플래그에도 반영한다. 이 헬퍼들이 Free의 기본 합계에 일괄 적용되는지는 미확인이다.
- JAM Software는 Free의 할당량에 ADS, 하드링크 중복 제거, 볼륨 중복 제거가 반영되지 않는다고 명시한다. 우리 집계와 비교할 때는 기본 스트림만 가진 단일 링크 파일을 기준으로 삼는다. ADS와 하드링크의 정확도는 두 백엔드의 픽스처로 확인한다. Free의 WinSxS 합계, sparse 보정 경로, 클라우드 재분석 디렉터리 진입 조건은 미확인이다. [JAM Software의 Free 에디션 용량 차이 설명](https://knowledgebase.jam-software.com/treesize_free/index1.shtml)

## 3. 증분 갱신·메모리·장치 정보

- 바이너리에 NTFS 변경 저널 모듈의 Delphi 메타데이터(`0x0281b9cb`)가 있다. 저널 IOCTL에서 스캔 결과나 스냅샷까지 이어지는 호출 경로는 미확인이다.
- 노드당 메모리, 이름 저장 방식, 장치 종류 판별 질의는 미확인이다.

## 적용 제안

1. `src/scan/mft.rs`에서 **오프셋을 지정한 비동기 읽기 2–4개**를 실험한다. 지금의 동기식 4 MiB 읽기와 256 KiB·1 MiB 요청을 각각 비교한다. 기대 효과는 장치 읽기와 FILE 레코드 파싱을 겹치는 것이다. C:와 D:에서 반복해 게시 지연과 최대 작업 집합을 재고, 노드 수·고유 할당량·갭과 ADS 픽스처의 차이를 확인한 뒤 채택을 판단한다.
2. `src/scan/mft.rs`에서 **MFT 매핑 복구 경로**로 `$MFT` 핸들을 통한 extent 질의를 검토한다. 개별 레코드 재검증 후보인 `FSCTL_GET_NTFS_FILE_RECORD`는 요청 번호 이하에서 다른 레코드를 반환할 수 있어 번호와 시퀀스를 검사한다. 기대 효과는 초기 매핑이나 재검증이 실패할 때 복구 범위를 넓히는 것이다. 분할·재사용 레코드 픽스처와 C:·D: 읽기 전용 실측으로 검증한 뒤 채택을 판단한다. [Microsoft 개별 레코드 반환 규칙](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ni-ntifs-fsctl_get_ntfs_file_record)
3. Dir의 64 KiB 열거 크기는 이미 같다. 파일 ID와 재분석 태그를 한 번에 받을 수 있는 현행 `FileIdExtdDirectoryInfo`를 유지한다.
