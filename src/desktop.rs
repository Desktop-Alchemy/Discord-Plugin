use anyhow::{Context, Result};
use std::{
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, BSTR},
    Win32::{
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            Variant::VARIANT,
        },
        UI::Accessibility::*,
    },
};
const PROFILE: &[&str] = &[
    "Manage profile and status",
    "管理个人资料和状态",
    "管理個人資料與狀態",
];
const JOIN: &[&str] = &["Join Call", "加入通话", "加入通話"];
const DECLINE: &[&str] = &[
    "Dismiss",
    "Decline",
    "Decline Call",
    "拒绝",
    "拒接",
    "拒絕",
    "Dismiss Call",
    "忽略來電",
    "忽略来电",
];
const CONTROL_WAIT: Duration = Duration::from_millis(850);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    Online,
    Idle,
    Dnd,
    Invisible,
}

impl Presence {
    const ALL: [Self; 4] = [Self::Online, Self::Idle, Self::Dnd, Self::Invisible];

    fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Online => &["Online", "在线", "在線", "線上", "上線"],
            Self::Idle => &["Idle", "离开", "離開", "閒置", "閑置"],
            Self::Dnd => &["Do Not Disturb", "请勿打扰", "請勿打擾", "勿擾"],
            Self::Invisible => &["Invisible", "隐身", "隱身", "隱形"],
        }
    }
}

fn matches_username(value: &str, username: &str) -> bool {
    value.trim_start_matches('@').eq_ignore_ascii_case(username)
}

fn profile_presence(lines: &[String], username: &str) -> Option<Presence> {
    let mut lines = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty());
    let last = lines.next_back()?;
    let previous = lines.next_back();
    Presence::ALL.into_iter().find(|presence| {
        presence.labels().iter().any(|label| {
            if last.eq_ignore_ascii_case(label) {
                return previous.is_some_and(|value| matches_username(value, username));
            }
            // Chromium may expose the profile as a single line of text.
            last.strip_suffix(label).is_some_and(|prefix| {
                prefix.ends_with(char::is_whitespace)
                    && prefix
                        .split_whitespace()
                        .next_back()
                        .is_some_and(|value| matches_username(value, username))
            })
        })
    })
}

struct Automation(IUIAutomation);

impl Automation {
    fn with_client<T>(work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _com = Com;
        let client: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
        let timeouts: IUIAutomation2 = client.cast()?;
        unsafe {
            timeouts.SetConnectionTimeout(300)?;
            timeouts.SetTransactionTimeout(350)?;
        }
        let automation = Self(client);
        work(&automation)
    }

    fn condition(
        &self,
        property: UIA_PROPERTY_ID,
        value: VARIANT,
    ) -> Result<IUIAutomationCondition> {
        Ok(unsafe { self.0.CreatePropertyCondition(property, &value)? })
    }

    fn find(
        &self,
        root: &IUIAutomationElement,
        condition: &IUIAutomationCondition,
    ) -> Result<Vec<IUIAutomationElement>> {
        let found = unsafe { root.FindAll(TreeScope_Descendants, condition)? };
        let count = unsafe { found.Length()? };
        (0..count.min(32))
            .map(|i| Ok(unsafe { found.GetElement(i)? }))
            .collect()
    }

    fn named(
        &self,
        root: &IUIAutomationElement,
        kind: UIA_CONTROLTYPE_ID,
        names: &[&str],
    ) -> Result<Option<IUIAutomationElement>> {
        let kind = self.condition(UIA_ControlTypePropertyId, kind.0.into())?;
        let names: Vec<_> = names
            .iter()
            .map(|name| {
                self.condition(UIA_NamePropertyId, VARIANT::from(BSTR::from(*name)))
                    .map(Some)
            })
            .collect::<Result<_>>()?;
        let names = unsafe { self.0.CreateOrConditionFromNativeArray(&names)? };
        let condition = unsafe { self.0.CreateAndCondition(&kind, &names)? };
        Ok(unique(self.find(root, &condition)?))
    }

    fn parent(&self, element: &IUIAutomationElement) -> Result<IUIAutomationElement> {
        Ok(unsafe { self.0.ControlViewWalker()?.GetParentElement(element)? })
    }

    fn profile_lines(&self, root: &IUIAutomationElement) -> Result<Vec<String>> {
        let Some(button) = self.named(root, UIA_ButtonControlTypeId, PROFILE)? else {
            return Ok(Vec::new());
        };
        let parent = self.parent(&button)?;
        let texts = self.condition(UIA_ControlTypePropertyId, UIA_TextControlTypeId.0.into())?;
        Ok(self
            .find(&parent, &texts)?
            .iter()
            .filter_map(name)
            .collect())
    }

    fn matches_account(&self, root: &IUIAutomationElement, username: &str) -> Result<bool> {
        Ok(self.profile_lines(root)?.iter().any(|line| {
            line.split_whitespace()
                .any(|part| matches_username(part, username))
        }))
    }

    fn root(&self, pid: u32, username: &str) -> Result<IUIAutomationElement> {
        let executable = executable_path(pid).context("Discord IPC process unavailable")?;
        let desktop = unsafe { self.0.GetRootElement()? };
        let condition = self.condition(
            UIA_ClassNamePropertyId,
            VARIANT::from(BSTR::from("Chrome_WidgetWin_1")),
        )?;
        let windows = unsafe { desktop.FindAll(TreeScope_Children, &condition)? };
        let length = unsafe { windows.Length()? };
        for index in 0..length.min(64) {
            let root = unsafe { windows.GetElement(index)? };
            let owner = unsafe { root.CurrentProcessId()? } as u32;
            // Discord can serve IPC in a different process from its Electron window.
            if (owner == pid
                || executable_path(owner)
                    .is_some_and(|image| image.eq_ignore_ascii_case(&executable)))
                && self.matches_account(&root, username).unwrap_or(false)
            {
                return Ok(root);
            }
        }
        anyhow::bail!("Discord desktop controls are unavailable")
    }

    fn document(
        &self,
        root: &IUIAutomationElement,
        expected: &str,
    ) -> Result<Option<IUIAutomationElement>> {
        let kind = self.condition(
            UIA_ControlTypePropertyId,
            UIA_DocumentControlTypeId.0.into(),
        )?;
        Ok(unique(
            self.find(root, &kind)?
                .into_iter()
                .filter(|element| value(element).as_deref() == Some(expected))
                .collect(),
        ))
    }

    fn incoming(&self, document: &IUIAutomationElement, expected: &str) -> Result<bool> {
        for prop in [
            UIA_ValueValuePropertyId,
            UIA_LegacyIAccessibleValuePropertyId,
        ] {
            let condition = self.condition(prop, VARIANT::from(BSTR::from(expected)))?;
            if self
                .find(document, &condition)?
                .iter()
                .filter_map(name)
                .any(|label| {
                    ["Incoming Call", "来电", "來電"]
                        .iter()
                        .any(|marker| label.contains(marker))
                })
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn unique<T>(mut values: Vec<T>) -> Option<T> {
    (values.len() == 1).then(|| values.remove(0))
}

fn executable_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut path = [0_u16; 2048];
    let mut size = path.len() as u32;
    let success = unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size) };
    unsafe {
        CloseHandle(handle);
    }
    (success != 0).then(|| String::from_utf16_lossy(&path[..size as usize]))
}

fn name(element: &IUIAutomationElement) -> Option<String> {
    unsafe { element.CurrentName().ok().map(|name| name.to_string()) }
}

fn value(element: &IUIAutomationElement) -> Option<String> {
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .and_then(|pattern| pattern.CurrentValue())
            .or_else(|_| {
                element
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                        UIA_LegacyIAccessiblePatternId,
                    )
                    .and_then(|pattern| pattern.CurrentValue())
            })
            .ok()
            .map(|value| value.to_string())
    }
}

fn invoke(control: &IUIAutomationElement) -> Result<()> {
    unsafe {
        anyhow::ensure!(
            control.CurrentIsEnabled()?.as_bool() && !control.CurrentIsOffscreen()?.as_bool(),
            "Discord control is unavailable"
        );
        if let Ok(pattern) =
            control.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
        {
            pattern.Invoke()?;
        } else {
            control
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                    UIA_LegacyIAccessiblePatternId,
                )?
                .DoDefaultAction()?;
        }
    }
    Ok(())
}

pub(crate) fn read_presence(pid: u32, username: &str) -> Option<Presence> {
    Automation::with_client(|automation| {
        let root = automation.root(pid, username)?;
        Ok(profile_presence(
            &automation.profile_lines(&root)?,
            username,
        ))
    })
    .ok()
    .flatten()
}

fn wait_for<T>(mut find: impl FnMut() -> Result<Option<T>>) -> Result<Option<T>> {
    let deadline = Instant::now() + CONTROL_WAIT;
    loop {
        if let Some(found) = find()? {
            return Ok(Some(found));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(45));
    }
}

pub(crate) fn decline(pid: u32, username: &str, channel: &str, deadline: Instant) -> Result<()> {
    let expected = format!("https://discord.com/channels/@me/{channel}");
    Automation::with_client(|automation| {
        let mut root = automation.root(pid, username).ok();
        let direct = root
            .as_ref()
            .and_then(|root| automation.document(root, &expected).ok().flatten());
        if direct.is_none() {
            crate::incoming::open_discord(Some(channel))?;
        }
        let document = match direct {
            Some(document) => document,
            None => wait_for(|| {
                root = automation.root(pid, username).ok();
                match &root {
                    Some(root) => automation.document(root, &expected),
                    None => Ok(None),
                }
            })?
            .context("Discord did not open the incoming private conversation")?,
        };
        let root = root.context("Discord desktop window is unavailable")?;
        anyhow::ensure!(
            automation.matches_account(&root, username)?,
            "Discord account changed"
        );
        anyhow::ensure!(
            automation.incoming(&document, &expected)?,
            "Discord did not show this call as incoming"
        );
        let join = automation
            .named(&document, UIA_ButtonControlTypeId, JOIN)?
            .context("Discord did not show the call controls")?;
        let controls = automation.parent(&join)?;
        let group = automation.parent(&controls)?;
        let decline = automation
            .named(&group, UIA_ButtonControlTypeId, DECLINE)?
            .context("Discord reject control unavailable")?;
        anyhow::ensure!(Instant::now() < deadline, "Discord call alert expired");
        invoke(&decline)?;
        wait_for(|| Ok((!automation.incoming(&document, &expected)?).then_some(())))?
            .context("Discord did not confirm dismissing this call")?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_the_authenticated_users_presence() {
        let read = |lines: &[&str], username| {
            profile_presence(
                &lines.iter().map(|line| (*line).into()).collect::<Vec<_>>(),
                username,
            )
        };
        assert_eq!(
            read(&["Display Name", "tester", "Idle"], "tester"),
            Some(Presence::Idle)
        );
        assert_eq!(
            read(&["Tester @tester Do Not Disturb"], "tester"),
            Some(Presence::Dnd)
        );
        assert_eq!(
            read(&["@tester", "隱身"], "tester"),
            Some(Presence::Invisible)
        );
        assert_eq!(
            read(&["tester", "Online"], "tester"),
            Some(Presence::Online)
        );
        assert_eq!(read(&["tester", "idle", "Online"], "tester"), None);
        assert_eq!(read(&["tester", "Offline"], "tester"), None);
        assert_eq!(read(&["tester", "unknown"], "tester"), None);
    }
}
