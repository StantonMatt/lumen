// Runs inside KWin for as long as Lumen needs it, so windows return even if Lumen is killed.
// HOST is Lumen's D-Bus name, TARGET the streamed monitor. KWin tells what it sees, Lumen decides.
const known = new Map(), moved = new Map();
let count = 0, uses = 0, launcherClosed = 0, usedHere = 0, emptied = 0, leaving = 0;
// A program the viewer started: the names its window can have, and since when we wait for it.
let started = { names: [], since: 0 };
let last = workspace.activeWindow, desktop = workspace.currentDesktop;
const here = w => !!w && w.output.name == TARGET;
const shell = w => !!w && !w.desktopWindow && (w.dock || /plasmashell|krunner/.test(w.resourceClass));
const ago = time => Math.min(Date.now() - time, 1e6) | 0;
const target = () => workspace.screens.find(s => s.name == TARGET);
const onDesktop = w => w.onAllDesktops || w.desktops.includes(workspace.currentDesktop);

function know(w) {
	const id = String(w.internalId);
	if (!known.has(id)) {
		const info = { w, id, number: ++count, since: Date.now(), raised: 0, used: 0 };
		w.minimizedChanged.connect(() => { if (!w.minimized) info.raised = Date.now(); });
		w.demandsAttentionChanged.connect(() => arrived(w));
		// Someone has moved it on. If the streamed monitor itself is gone, KWin has sent it home.
		w.outputChanged.connect(() => { if (!leaving && !here(w) && target()) moved.delete(id); });
		known.set(id, info);
	}
	return known.get(id);
}
workspace.stackingOrder.forEach((w, i) => Object.assign(know(w), { since: 0, used: i - 1e6 }));
workspace.windowAdded.connect(know);
workspace.windowRemoved.connect(w => [known, moved].forEach(map => map.delete(String(w.internalId))));
workspace.currentDesktopChanged.connect(() => { desktop = workspace.currentDesktop; });

workspace.windowActivated.connect(w => {
	const before = last, switching = workspace.currentDesktop != desktop;
	// Asked for a window on another desktop, KWin switches there first with nothing active, and then activates it at once.
	if (switching && !w) {
		emptied = Date.now();
		return;
	}
	const idle = emptied && ago(emptied) > 50;
	emptied = 0;
	last = w;
	if (w) know(w).used = ++uses;
	// KWin chooses the next window itself after a close, a minimize or a desktop switch.
	const chosen = switching || !!before && (before.deleted || before.minimized || before.hidden);
	if (chosen && shell(before)) launcherClosed = Date.now();
	else if (here(chosen ? before : w)) usedHere = Date.now();
	if (!w || here(w) || !(w.normalWindow || w.dialog)) return;
	// KWin activates a new window before it announces it.
	const info = know(w), minimized = ago(info.raised) < 100;
	const pointer = workspace.screenAt(workspace.cursorPos).name == TARGET;
	const over = shell(workspace.windowAt(workspace.cursorPos, 1)[0]);
	// KWin asks for proof of a user action, but not from X11 windows and not while no window is active.
	const proven = !!before && !idle && !String(w).startsWith("KWin::X11Window");
	callDBus(HOST, "/", "org.lumen.Follow", "Activated", info.number, chosen, pointer, proven, over,
		ago(launcherClosed), ago(usedHere), ago(info.since), yes => {
			if (yes && known.has(info.id)) bring(w, minimized);
		});
});

function bring(w, minimized) {
	// The main window takes its dialogs along.
	let main = w;
	while (main.transientFor) main = main.transientFor;
	if (here(main)) main = w;
	const { x, y, width, height } = main, was = { x, y, width, height }, id = String(main.internalId);
	// Asked for again, it still belongs where it came from.
	if (!moved.has(id)) moved.set(id, { w: main, home: main.output, was, desktops: [...main.desktops], minimized });
	// Before it becomes active, or KWin switches the desktop for everyone.
	if (!onDesktop(main)) main.desktops = [workspace.currentDesktop];
	workspace.sendClientToScreen(main, target());
}

// "Open apps": Lumen always has one question open, and its answer is the next order.
function next(answer) {
	callDBus(HOST, "/", "org.lumen.Follow", "Next", answer, order => {
		let done = "failed";
		try {
			done = obey(...order.split("\t"));
		} finally {
			next(done);
		}
	});
}

function obey(what, ...names) {
	if (what == "list") return list();
	if (what != "start") return what && fetch(what);
	started = { names, since: Date.now() };
	return "ready";
}

// Its first window that opens or wants to come to the front belongs here, wherever KWin puts it.
function arrived(w) {
	if (!w || !w.normalWindow || ago(started.since) > 20000) return;
	const names = [w.desktopFileName, w.resourceClass].map(name => String(name).toLowerCase());
	if (!started.names.some(name => name && names.includes(name.toLowerCase()))) return;
	started.since = 0;
	fetch(know(w).number);
}
workspace.windowAdded.connect(arrived);
workspace.windowActivated.connect(arrived);

function list() {
	const screens = [...workspace.screens].sort((a, b) => a.geometry.x - b.geometry.x || a.geometry.y - b.geometry.y);
	const shown = [...known.values()].filter(({ w }) => (w.normalWindow || w.dialog)
		&& !w.skipTaskbar && !w.transientFor && !w.modal && !w.excludeFromCapture);
	const rows = shown.sort((a, b) => b.used - a.used).map(({ w, number }) => {
		const flags = w.minimized | !onDesktop(w) << 1 | w.active << 2 | w.demandsAttention << 3;
		return [number, w.desktopFileName || w.resourceClass, screens.indexOf(w.output), flags, w.caption];
	});
	// Programs choose their names and titles. None of them may start a new cell or row.
	const row = cells => cells.map(cell => String(cell).replace(/\s+/g, " ")).join("\t");
	return [[screens.length, screens.indexOf(target())], ...rows].map(row).join("\n");
}

function fetch(number) {
	const { w } = [...known.values()].find(info => info.number == number) || {};
	if (!w) return "gone";
	const away = !here(w) || !onDesktop(w);
	if (away) bring(w, w.minimized);
	w.minimized = false;
	workspace.activeWindow = w;
	return away ? "moved" : "here";
}
next("");

const alive = new QTimer();
alive.interval = 500;
alive.timeout.connect(() => callDBus("org.freedesktop.DBus", "/", "org.freedesktop.DBus", "NameHasOwner", HOST, yes => {
	if (yes) return;
	if (!leaving++) {
		alive.interval = 100;
		for (const { w, home, was } of moved.values()) {
			// It may be home already, or its monitor unplugged.
			if (!here(w) || !workspace.screens.includes(home)) continue;
			workspace.sendClientToScreen(w, home);
			if (!w.fullScreen && !w.maximizeMode && !w.tile) w.frameGeometry = was;
		}
	}
	// Hidden before it has its old size back, a window would keep the size it had here. Slow programs take a while.
	// After 2 seconds it's hidden anyway, because Lumen's next script waits no longer than 3 for this one.
	for (const [id, { w, was, desktops, minimized }] of moved) {
		const back = Math.abs(w.width - was.width) < 2 && Math.abs(w.height - was.height) < 2;
		if (!back && leaving < 20) continue;
		w.desktops = desktops;
		if (minimized) w.minimized = true;
		moved.delete(id);
	}
	if (moved.size) return;
	alive.stop();
	callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", "lumen-follow");
}));
alive.start();
