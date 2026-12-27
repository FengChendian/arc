use super::*;

pub(in crate::sync) fn conflict_name(
    key: &str,
    time: std::time::SystemTime,
    occupied: impl Fn(&str) -> Result<bool>,
) -> Result<String> {
    let stamp = jiff::Timestamp::try_from(time)
        .map_err(|_| LOCAL)?
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d_%H%M%S")
        .to_string();
    let (parent, name) = key.split_at(key.rfind('/').map_or(0, |n| n + 1));
    let (stem, extension) =
        name.split_at(name.rfind('.').filter(|i| *i != 0).unwrap_or(name.len()));
    for i in 0..1000 {
        let suffix = if i == 0 {
            format!("_冲突_{stamp}")
        } else {
            format!("_冲突_{stamp}_{i}")
        };
        let mut stem = stem;
        while stem.encode_utf16().count()
            + suffix.encode_utf16().count()
            + extension.encode_utf16().count()
            > 255
        {
            stem = stem
                .split_at(stem.char_indices().next_back().ok_or(UNSAFE)?.0)
                .0;
        }
        let copy = format!("{parent}{stem}{suffix}{extension}");
        if !occupied(&copy)? {
            return Ok(copy);
        }
    }
    Err("冲突副本名称已被占用，请手动另存本地文件".into())
}
