// Runs inside KWin for as long as Lumen needs it, so windows return even if Lumen is killed.
// HOST is Lumen's D-Bus name, TARGET the streamed monitor. KWin tells what it sees, Lumen decides.
const known = new Map(), moved = new Map();
let count = 0, launcherClosed = 0, usedHere = 0;
let last = workspace.activeWindow, desktop = workspace.currentDesktop;
const here = w => !!w && w.output.name == TARGET;
const shell = w => !!w && !w.desktopWindow && (w.dock || /plasmashell|krunner/.test(w.resourceClass));
const ago = time => Math.min(Date.now() - time, 1e6) | 0;

function know(w) {
	const id = String(w.internalId);
	if (!known.has(id)) {
		const info = { id, number: ++count, since: Date.now(), raised: 0 };
		w.minimizedChanged.connect(() => { if (!w.minimized) info.raised = Date.now(); });
		known.set(id, info);
	}
	return known.get(id);
}
workspace.windowList().forEach(w => know(w).since = 0);
workspace.windowAdded.connect(know);
workspace.windowRemoved.connect(w => [known, moved].forEach(map => map.delete(String(w.internalId))));
workspace.currentDesktopChanged.connect(() => { desktop = workspace.currentDesktop; });

workspace.windowActivated.connect(w => {
	const before = last, switching = workspace.currentDesktop != desktop;
	// Asked for a window on another desktop, KWin switches there first with nothing active.
	if (switching && !w) return;
	last = w;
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
	const proven = !!before && !String(w).startsWith("KWin::X11Window");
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
	const { x, y, width, height } = main;
	const free = !main.fullScreen && !main.maximizeMode && !main.tile;
	moved.set(String(main.internalId), { w: main, home: main.output, minimized, place: free && { x, y, width, height } });
	workspace.sendClientToScreen(main, workspace.screens.find(s => s.name == TARGET));
}

const alive = new QTimer();
alive.interval = 500;
alive.timeout.connect(() => callDBus("org.freedesktop.DBus", "/", "org.freedesktop.DBus", "NameHasOwner", HOST, yes => {
	if (yes) return;
	alive.stop();
	for (const { w, home, minimized, place } of moved.values()) {
		// Someone may have moved it on, or unplugged its monitor.
		if (!here(w) || !workspace.screens.includes(home)) continue;
		workspace.sendClientToScreen(w, home);
		if (place && !w.fullScreen && !w.maximizeMode && !w.tile) w.frameGeometry = place;
		if (minimized) w.minimized = true;
	}
	callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", "lumen-follow");
}));
alive.start();
