mod adb;
use anyhow::{Result, bail, ensure};
fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut device = adb::Adb::default();
    if args.first().is_some_and(|s| s == "--serial") {
        ensure!(args.len() >= 3, "--serial requires device and command");
        device.serial = Some(args.remove(1));
        args.remove(0);
    }
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["displays"] => device.displays()?,
        ["doctor"] => device.doctor()?,
        ["adb-bench"] => device.bench(8)?,
        ["adb-bench", mib] => device.bench(mib.parse()?)?,
        _ => bail!("usage: droidlink [--serial SERIAL] displays|doctor|adb-bench [MiB]"),
    };
    println!("{result}");
    Ok(())
}
