// SPDX-License-Identifier: MIT OR Apache-2.0
//! Clipboard requests use a separate socket and their own bounded deadline.
//! The caller owns focus and local sequence checks. Never log clipboard bytes.
use crate::session::{self, DisplayLink, Session};
use anyhow::{Result, ensure};
use droidlink_proto::clipboard::Client;
use std::time::Duration;

pub(crate) struct Link {
    session: Session,
    client: Client,
}

impl Link {
    pub(crate) fn connect(target: &DisplayLink) -> Result<Self> {
        ensure!(
            target.clipboard_enabled(),
            "clipboard disabled for this session"
        );
        Self::open(target, None)
    }

    fn open(target: &DisplayLink, trial: Option<&[u8; 16]>) -> Result<Self> {
        let mut session = target.open()?;
        session.io.set_read_timeout(Some(Duration::from_secs(6)))?;
        session.io.set_write_timeout(Some(Duration::from_secs(6)))?;
        let client = Client::start(&mut session.io, trial)?;
        Ok(Self { session, client })
    }
    pub(crate) fn poll(&mut self) -> Result<Option<String>> {
        self.client.poll(&mut self.session.io)
    }
    pub(crate) fn read(&mut self) -> Result<Option<String>> {
        self.client.read(&mut self.session.io)
    }
    pub(crate) fn write(&mut self, text: &str) -> Result<()> {
        self.client.write(&mut self.session.io, text)
    }
    fn finish(self) -> Result<()> {
        let Self {
            mut session,
            client,
        } = self;
        client.finish(&mut session.io)
    }
}

// Only the locally requested check can select the trial. The server accepts
// two fresh markers, never returning the prior device clip to the host.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn trial(adb: &crate::adb::Adb) -> Result<String> {
    use std::fmt::Write;
    let target = DisplayLink::generic(adb.pinned()?, None);
    let key = session::random::<16>()?;
    let mut label = String::new();
    for b in key {
        write!(label, "{b:02x}")?;
    }
    let from_host = format!("DroidPane {label} host\n 文字 😀 ");
    let from_agent = format!("DroidPane {label} device\n 文字 😀 ");
    let mut link = Link::open(&target, Some(&key))?;
    link.write(&from_host)?;
    ensure!(link.poll()?.is_none(), "write produced an echo");
    ensure!(
        link.poll()?.as_ref() == Some(&from_agent),
        "missing device update"
    );
    ensure!(link.poll()?.is_none(), "duplicate device update");
    ensure!(
        link.read()?.as_ref() == Some(&from_agent),
        "clipboard verification failed"
    );
    link.finish()?;
    Ok("PASS clipboard-check host_to_device=1 device_to_host=1 echoes=0 duplicates=0 restored=true".into())
}
