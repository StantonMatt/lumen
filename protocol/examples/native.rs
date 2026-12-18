//! Headless counterpart of bench/probe.c. Run only inside bench/link.py's private namespaces.
use std::{fs, io, net::IpAddr, os::unix::fs::DirBuilderExt, path::Path, process::Stdio, time::Duration};

use lumen_protocol::{
	Identity, SERVER_NAME, connect,
	media::{Event, Receiver},
};
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	process::Command,
	time::timeout,
};

fn init(dir: &Path) -> io::Result<()> {
	fs::create_dir_all(dir.parent().unwrap())?;
	fs::DirBuilder::new().mode(0o700).create(dir)?;
	for side in ["host", "client"] {
		let id = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).map_err(io::Error::other)?;
		fs::write(dir.join(format!("{side}.der")), id.cert.der())?;
		fs::write(dir.join(format!("{side}.key")), id.signing_key.serialize_der())?;
	}
	Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	let args = std::env::args().skip(1).collect::<Vec<_>>();
	if let [op, path] = args.as_slice()
		&& op == "init"
	{
		return Ok(init(Path::new(path))?);
	}
	let [op, path, host, local, seconds, decoder, csv, samples] = args.as_slice() else {
		return Err("Use bench/link.py".into());
	};
	if op != "probe" {
		return Err("expected probe".into());
	}
	let dir = Path::new(path);
	let identity = Identity {
		certificate: fs::read(dir.join("client.der"))?.into(),
		key: PrivatePkcs8KeyDer::from(fs::read(dir.join("client.key"))?).into(),
	};
	let peer = fs::read(dir.join("host.der"))?.into();
	let connection = connect(
		local.parse()?,
		&identity,
		(host.parse::<IpAddr>()?, 50011).into(),
		&peer,
	)
	.await?;
	let (mut receiver, width, height, _) = Receiver::start(&connection).await?;
	let mut child = Command::new(decoder)
		.args([
			"--native",
			"--out",
			csv,
			"--link-samples",
			samples,
			"--width",
			&width.to_string(),
			"--height",
			&height.to_string(),
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.kill_on_drop(true)
		.spawn()?;
	let mut input = child.stdin.take().unwrap();
	let mut output = child.stdout.take().unwrap();
	let end = tokio::time::Instant::now() + Duration::from_secs(seconds.parse()?);
	while let Ok(event) = tokio::time::timeout_at(end, receiver.next()).await {
		if let Event::Video { id, data } = event? {
			input.write_u32(data.len() as u32).await?;
			input.write_u32(id).await?;
			input.write_all(data).await?;
			receiver.decoded(id, output.read_u8().await? == 1);
		}
	}
	let s = receiver.stats();
	eprintln!(
		"video_stats frames={} recovered={} unrepaired={} shards_recovered={} redundant_parity={} late_pkts={} bad_pkts={}",
		s.frames_delivered,
		s.frames_recovered,
		s.frames_unrepaired,
		s.shards_recovered,
		s.redundant_parity,
		s.late_packets,
		s.bad_packets,
	);
	drop(input);
	connection.close(0u32.into(), b"done");
	if !timeout(Duration::from_secs(4), child.wait()).await??.success() {
		return Err("decoder failed".into());
	}
	Ok(())
}
