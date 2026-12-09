//! 계약 파일. 저장 장치 목록. 파일 스캔 없이 즉시 동작한다. 구현은 W1.
//! 시그니처를 바꾸려면 총괄에게 먼저 알린다.

#[cfg(windows)]
mod config;
#[cfg(windows)]
mod device_cache;
#[cfg(windows)]
mod hardware;
#[cfg(windows)]
mod smart;
#[cfg(windows)]
mod windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Ssd,
    Hdd,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Drive {
    /// 예: "C:". 문자가 없는 볼륨은 목록에 넣지 않는다.
    pub letter: String,
    /// 볼륨 GUID 경로. 문자는 재연결 때 바뀔 수 있으므로 이것으로 같은 볼륨인지 확인한다.
    pub volume_guid: String,
    pub label: String,
    /// 예: "NTFS", "exFAT"
    pub filesystem: String,
    pub media: Media,
    /// 예: "NVMe", "SATA", "USB". 모르면 "Unknown".
    pub bus: String,
    /// 물리 디스크의 제품 이름.
    pub model: String,
    /// 뽑힐 수 있는 연결(USB 등)이면 true. 이 위에 둔 것은 디스크가 없을 때 쓸 수 없다.
    pub detachable: bool,
    /// Windows가 설치된 볼륨.
    pub system: bool,
    pub size: u64,
    pub free: u64,
    /// 펌웨어 버전. 모르면 빈 문자열.
    pub firmware: String,
    /// 회전 속도. SSD는 Some(0), 모르면 None.
    pub rotation_rpm: Option<u32>,
    /// TRIM 지원. 모르면 None.
    pub trim: Option<bool>,
    /// 장치가 보고한 상태. USB 브리지 등으로 읽지 못하면 None.
    pub health: Option<Health>,
    /// 장치 정보를 직접 읽은 시각, 캐시를 썼다면 캐시의 관측 시각(유닉스 초 UTC).
    /// 장치 정보를 전혀 확인하지 못한 경우는 None이다. size/free는 현재 값이다.
    pub device_info_observed_at: Option<i64>,
}

/// 장치가 스스로 보고한 값만 담는다. 해석(예: 기록 방식, 쓰기 내구성 등급)은 넣지 않는다.
/// 그런 특성은 model 문자열로 LLM이 판단한다. 각 필드는 읽지 못하면 None.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Health {
    /// 장치의 종합 판정. false면 고장 예고.
    pub ok: Option<bool>,
    pub temperature_c: Option<u32>,
    pub power_on_hours: Option<u64>,
    /// SSD 수명 소모율(%). NVMe의 percentage used.
    pub wear_percent: Option<u32>,
    /// SSD 누적 기록량(바이트).
    pub written_bytes: Option<u64>,
    /// HDD 재할당 섹터 수.
    pub reallocated_sectors: Option<u64>,
    /// HDD 대기 중 불량 섹터 수.
    pub pending_sectors: Option<u64>,
}

/// 지금 연결된 볼륨. 기본 장치 정보는 100ms 목표로 확인하고 SMART 응답은 더 기다린다.
pub fn list() -> Result<Vec<Drive>, String> {
    list_excluding(&[])
}

/// 제외한 드라이브 문자는 볼륨 핸들이나 장치 정보를 질의하기 전에 건너뛴다.
/// 항목은 `"E:"`처럼 드라이브 문자로 지정하며 대소문자를 구분하지 않는다.
pub fn list_excluding(excluded: &[String]) -> Result<Vec<Drive>, String> {
    #[cfg(windows)]
    return windows::list(&effective_exclusions(excluded)?);
    #[cfg(not(windows))]
    {
        let _ = excluded;
        Err("drive enumeration requires Windows".into())
    }
}

/// 사용자 프로필의 영구 제외 목록. 설정이 없거나 읽을 수 없으면 빈 목록이다.
pub fn excluded() -> Vec<String> {
    read_excluded().unwrap_or_default()
}

/// 드라이브 문자를 검증하고 영구 제외 목록을 원자적으로 교체한다.
pub fn set_excluded(values: &[String]) -> Result<(), String> {
    let exclude = normalize_exclusions(values)?;
    #[cfg(windows)]
    return config::write(exclude).map_err(|error| error.to_string());
    #[cfg(not(windows))]
    {
        let _ = exclude;
        Err("drive exclusions require Windows".into())
    }
}

pub(crate) fn effective_exclusions(extra: &[String]) -> Result<Vec<String>, String> {
    let mut exclude = read_excluded()?;
    exclude.extend(normalize_exclusions(extra)?);
    exclude.sort_unstable();
    exclude.dedup();
    Ok(exclude)
}

pub(crate) fn read_excluded() -> Result<Vec<String>, String> {
    #[cfg(windows)]
    return config::read();
    #[cfg(not(windows))]
    Ok(Vec::new())
}

pub(crate) fn volume_key(volume: &str) -> Option<char> {
    let key = match volume.as_bytes() {
        [key] | [key, b':'] | [key, b':', b'/' | b'\\'] => key.to_ascii_uppercase(),
        _ => return None,
    };
    key.is_ascii_uppercase().then_some(char::from(key))
}

fn normalize_exclusions(values: &[String]) -> Result<Vec<String>, String> {
    let mut keys = values
        .iter()
        .map(|value| {
            volume_key(value)
                .map(|key| format!("{key}:"))
                .ok_or_else(|| format!("invalid excluded drive: {value}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}
