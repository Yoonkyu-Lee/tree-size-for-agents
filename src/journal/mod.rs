//! 계약 파일. 근거 기록: CLI 호출과 그때 도구가 준 응답을 남겨, 사람이 UI에서 "그 숫자가 어디서 나왔나"를 대조한다.
//! cli는 next_id로 응답 ID를 만들고, 응답을 출력한 뒤 record를 호출한다.
//! 시그니처를 바꾸려면 총괄에게 먼저 알린다.

#[cfg(windows)]
mod storage;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    /// 짧고 사람이 옮겨 적을 수 있는 ID. 예: "ev-7k2m9q".
    pub id: String,
    /// 유닉스 초(UTC).
    pub at: i64,
    /// 실행된 명령 인자(프로그램 이름 제외).
    pub args: Vec<String>,
    pub exit_code: i32,
    /// 응답이 근거로 삼은 스냅샷. 스냅샷이 없는 명령(drives 등)은 빈 문자열.
    pub snapshot_id: String,
    pub volume_guid: String,
    /// 도구가 낸 응답 JSON 그대로. 스냅샷이 지워진 뒤에도 당시 숫자가 남는다.
    pub response: String,
}

/// 다음 응답에 쓸 ID를 만든다. cli가 봉투에 넣은 뒤 같은 ID로 record를 부른다.
pub fn next_id() -> String {
    let mut bytes = [0; 8];
    #[cfg(windows)]
    random_bytes(&mut bytes).expect("could not generate journal ID");
    #[cfg(not(windows))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut bytes))
            .expect("could not generate journal ID");
    }
    let value = u64::from_le_bytes(bytes);
    let alphabet = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut id = String::from("ev-");
    for shift in (0..64).step_by(5).rev() {
        id.push(char::from(alphabet[((value >> shift) & 31) as usize]));
    }
    id
}

#[cfg(windows)]
pub(crate) fn random_bytes(bytes: &mut [u8]) -> std::io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            u32::try_from(bytes.len()).map_err(std::io::Error::other)?,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "BCryptGenRandom failed ({status:#x})"
        )))
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.strip_prefix("ev-").is_some_and(|key| {
        (1..=32).contains(&key.len())
            && key
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

/// 기록을 추가한다. 실패해도 명령은 성공해야 하므로 오류를 돌려주지 않는다(조용히 건너뛴다).
/// 보존 한도(최근 500건, 전체 8 MiB)를 넘으면 오래된 것부터 버린다.
pub fn record(_entry: &Entry) {
    #[cfg(windows)]
    if std::env::var("TSA_NO_JOURNAL").as_deref() != Ok("1") && valid_id(&_entry.id) {
        let _ = storage::Journal::open(true).and_then(|journal| journal.record(_entry));
    }
}

/// after 다음의 기록을 오래된 순으로. after가 None이면 최근 limit건.
/// after가 보존 한도에서 밀려났으면 최근 limit건으로 다시 동기화한다.
pub fn list(_after: Option<&str>, _limit: usize) -> Vec<Entry> {
    list_matching(_after, _limit, |_| true)
}

pub(crate) fn list_matching(
    after: Option<&str>,
    limit: usize,
    include: impl FnMut(&Entry) -> bool,
) -> Vec<Entry> {
    #[cfg(windows)]
    if let Ok(journal) = storage::Journal::open(false) {
        return journal
            .list_matching(after, limit, include)
            .unwrap_or_default();
    }
    #[cfg(not(windows))]
    let _ = (after, limit, include);
    Vec::new()
}

pub fn get(_id: &str) -> Option<Entry> {
    #[cfg(windows)]
    if valid_id(_id) {
        return storage::Journal::open(false).ok()?.get(_id);
    }
    None
}

/// 기록을 모두 지운다(`tsa journal clear`).
pub fn clear() -> Result<(), String> {
    #[cfg(windows)]
    match storage::Journal::open(false) {
        Ok(journal) => return journal.clear().map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.to_string()),
    }
    Ok(())
}
