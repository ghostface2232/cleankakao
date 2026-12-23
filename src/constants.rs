// The legacy EVA client and the Qt-based client that ships as a separate app.
const KAKAOTALK_EXES: [&str; 2] = ["KakaoTalk.exe", "KakaoTalkUI.exe"];

pub fn is_kakaotalk_exe(name: &str) -> bool {
    KAKAOTALK_EXES
        .iter()
        .any(|exe| name.eq_ignore_ascii_case(exe))
}
