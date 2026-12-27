//! What went wrong, in the driver's words: the title says what happened, the body what to do about it. Technical errors
//! belong in the log and never reach the screen.

use crate::ui::{Mock, Sign, with_name};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    Declined,
    Unanswered,
    /// The phone took this car off its list.
    Forgotten,
    NotCasting,
    Outdated,
    CarLifeUnsupported,
    /// Never got through to the phone. Holds the app to open there, if there is one.
    Silent(Option<&'static str>),
    /// Had a picture before.
    Lost,
    TooHot,
    LowBattery,
    Unplugged,
    /// Somebody stopped casting on the phone.
    Stopped,
    ScreenOff,
    Account(String),
    /// Something else the phone wants to tell; it is already written for people.
    Said(String),
}

pub struct Advice {
    pub title: String,
    pub body: String,
    pub picture: Mock,
}

impl Trouble {
    /// The phone sends sentences, not codes. One that is not recognised is shown as it is.
    pub fn from_phone(words: &str) -> Self {
        let says = |parts: &[&str]| parts.iter().any(|p| words.contains(p));
        if says(&["已超时", "已过期"]) {
            Self::Unanswered
        } else if says(&["拒绝"]) {
            Self::Declined
        } else if says(&["移除此设备"]) {
            Self::Forgotten
        } else if says(&["版本不兼容", "更新两端"]) {
            Self::Outdated
        } else if says(&["先在手机上开启投屏", "投屏已关闭"]) {
            Self::NotCasting
        } else if says(&["虚拟屏已关闭"]) {
            Self::ScreenOff
        } else if says(&["温度过高"]) {
            Self::TooHot
        } else if says(&["断开电源"]) {
            Self::Unplugged
        } else if says(&["手机电量"]) {
            Self::LowBattery
        } else if says(&["投屏服务已停止"]) {
            Self::Stopped
        } else if says(&["账号", "会员", "试用", "卡密"]) {
            Self::Account(words.to_owned())
        } else {
            Self::Said(words.to_owned())
        }
    }

    /// The phone ended casting itself and hangs up right after saying so; calling back is pointless until it is started
    /// again there.
    pub fn ended_casting(&self) -> bool {
        matches!(self, Self::TooHot | Self::LowBattery | Self::Unplugged | Self::Stopped)
    }

    pub fn advice(&self, name: &str) -> Advice {
        let say = |title: &str, body: &str, picture| Advice { title: title.to_owned(), body: body.to_owned(), picture };
        let charge = "给手机充上电，再在手机上点“开始投屏”。";
        match self {
            Self::Declined => say("手机上点了“拒绝”", "再连一次，在手机上点“允许连接”。", Mock::Allow),
            Self::Unanswered => {
                say("手机上没有确认", "再连一次，在手机上点“允许连接”。没看到弹窗时，先解锁手机，打开 EVUI。", Mock::Allow)
            }
            Self::Forgotten => {
                say("手机已经移除了这台车", "再连一次，在手机上勾选“记住此设备”，点“允许连接”。", Mock::Allow)
            }
            Self::NotCasting => say("手机还没有开始投屏", "在手机的 EVUI 里点“开始投屏”，再重新连接。", Mock::Press("开始投屏")),
            Self::Outdated => {
                say("手机和车机的版本不匹配", "把手机上的 EVUI 更新到最新版，再重新连接。", Mock::Sign(Sign::Update, "需要更新"))
            }
            Self::CarLifeUnsupported => {
                say("这个 CarLife 版本连不上", "可以改用手机上的 EVUI 投屏。", Mock::Sign(Sign::Update, "暂不支持"))
            }
            Self::Silent(app) => Advice {
                title: with_name("", name, "没有回应"),
                body: match app {
                    Some(app) => format!("解锁手机，打开 {app}，看看是否还在投屏。"),
                    None => "解锁手机，看看 Wi-Fi 是否连着车机。".to_owned(),
                },
                picture: Mock::Sign(Sign::Link, "没有回应"),
            },
            Self::Lost => Advice {
                title: with_name("和", name, "的连接断了"),
                body: "看看手机是否还在车上，Wi-Fi 是否连着车机热点。".to_owned(),
                picture: Mock::Sign(Sign::Link, "连接已断开"),
            },
            Self::TooHot => say(
                "手机太热，投屏停了",
                "别放在无线充电板或太阳下。凉下来后，在手机上点“开始投屏”。",
                Mock::Sign(Sign::Heat, "温度过高"),
            ),
            Self::LowBattery => say("手机电量低，投屏停了", charge, Mock::Sign(Sign::Battery, "电量低")),
            Self::Unplugged => say("手机没在充电，投屏停了", charge, Mock::Sign(Sign::Battery, "没在充电")),
            Self::Stopped => say("手机上停止了投屏", "在手机的 EVUI 里点“开始投屏”。", Mock::Press("开始投屏")),
            Self::ScreenOff => {
                say("手机上的虚拟屏关了", "在手机的 EVUI 里点“开启虚拟屏”，画面会自动回来。", Mock::Press("开启虚拟屏"))
            }
            Self::Account(words) => say("投屏暂停了，请看手机", words, Mock::Sign(Sign::Account, "账号与会员")),
            Self::Said(words) => say("手机暂时不能投屏", words, Mock::App("请看手机")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything the Android app can say, with the file it says it in: a sentence reworded there must not silently
    /// lose its advice here.
    #[test]
    fn recognises_what_the_android_app_says() {
        const APP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../android-app/app/src/main/java/cn/evui/app/");
        let account = |s: &str| Trouble::Account(s.to_owned());
        let quota = "该账号今日试用已结束，明日 00:00 恢复，可兑换卡密继续使用。";
        let verify = "暂时无法验证使用权限，请在手机查看账号与会员";
        for (file, words, want) in [
            ("media/BridgeServer.kt", "手机已拒绝连接", Trouble::Declined),
            ("media/BridgeServer.kt", "连接确认已超时，请重新选择手机", Trouble::Unanswered),
            ("media/BridgeServer.kt", "请求已过期或无法保存记住状态，请重新连接", Trouble::Unanswered),
            ("media/BridgeServer.kt", "手机已移除此设备，请重新选择手机", Trouble::Forgotten),
            ("media/BridgeServer.kt", "网页与 Android 协议版本不兼容，请升级后重试", Trouble::Outdated),
            ("media/BridgeServer.kt", "请更新两端应用，使用手机确认连接", Trouble::Outdated),
            ("media/BridgeServer.kt", "请先在手机上开启投屏", Trouble::NotCasting),
            ("media/BridgeServer.kt", "连接已失效或投屏已关闭，请重新连接", Trouble::NotCasting),
            ("media/BridgeServer.kt", "虚拟屏已关闭，请在手机端重新开启", Trouble::ScreenOff),
            ("media/BridgeServer.kt", "Android 投屏服务已停止", Trouble::Stopped),
            ("media/BridgeServer.kt", verify, account(verify)),
            ("media/BridgeServer.kt", "配对尝试过于频繁，请稍后重试", Trouble::Said("配对尝试过于频繁，请稍后重试".into())),
            ("runtime/DeviceHealthMonitor.kt", "手机温度过高，已停止投屏以保护设备。请等待手机降温后重新开启。", Trouble::TooHot),
            ("runtime/DeviceHealthMonitor.kt", "手机电量 ", Trouble::LowBattery),
            ("runtime/DeviceHealthMonitor.kt", "手机断开电源已满 ", Trouble::Unplugged),
            ("account/AccountCasting.kt", quota, account(quota)),
        ] {
            assert_eq!(Trouble::from_phone(words), want);
            if let Ok(source) = std::fs::read_to_string(format!("{APP}{file}")) {
                assert!(source.contains(words), "the app no longer says {words:?}");
            }
        }
        let battery = "手机电量 14% 已达到保护阈值 15%，已自动停止投屏。请连接电源后重新开启，也可在电源设置调整阈值。";
        assert_eq!(Trouble::from_phone(battery), Trouble::LowBattery);
    }
}
