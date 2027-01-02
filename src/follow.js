// Runs inside KWin for as long as Lumen needs it, so windows return even if Lumen is killed.
// HOST is Lumen's D-Bus name, TARGET the streamed monitor. KWin tells what it sees, Lumen decides.
const known = new Map(), moved = new Map();
let count = 0, uses = 0, launcherClosed = 0, usedHere = 0, emptied = 0, leaving = 0;
// A program the viewer started: the names its window can have, and since when we wait for it.
let started = { names: [], since: 0 };
let last = workspace.activeWindow, desktop = workspace.currentDesktop;
// A phone can look at a part of the streamed monitor in its own shape: that shape, the part, and the window it shows.
let shape = null, part = null, shown = null;
// What Lumen was told last: the window of ours that has the keyboard, 0 for any while the phone sees the whole monitor, and
// -1 for one it doesn't see.
let told = 0;
const here = w => !!w && w.output.name == TARGET;
const shell = w => !!w && !w.desktopWindow && (w.dock || /plasmashell|krunner/.test(w.resourceClass));
const ago = time => Math.min(Date.now() - time, 1e6) | 0;
const target = () => workspace.screens.find(s => s.name == TARGET);
const rect = ({ x, y, width, height }) => ({ x, y, width, height });
const same = (a, b, sides = ["x", "y", "width", "height"]) => sides.every(side => Math.abs(a[side] - b[side]) < 2);
const sized = (a, b) => same(a, b, ["width", "height"]);
const amid = (area, width, height) =>
	({ x: area.x + (area.width - width) / 2, y: area.y + (area.height - height) / 2, width, height });
const onDesktop = w => w.onAllDesktops || w.desktops.includes(workspace.currentDesktop);
const main = w => w.transientFor ? main(w.transientFor) : w;
const large = w => w.fullScreen || w.maximizeMode != 0;
// Around everything that can change the part, the windows in it or the active one. Then no key from the phone goes to a
// window it doesn't see, whatever has happened.
const tells = act => (...args) => {
	try {
		return act(...args);
	} finally {
		const active = workspace.activeWindow, front = !part ? 0 : ours(active) ? know(main(active)).number : -1;
		if (front != told && !leaving) callDBus(HOST, "/", "org.lumen.Follow", "Front", told = front);
	}
};

function know(w) {
	const id = String(w.internalId);
	if (!known.has(id)) {
		const info = { w, id, number: ++count, since: Date.now(), raised: 0, used: 0 };
		w.minimizedChanged.connect(tells(() => {
			if (w.minimized) gone(w);
			else info.raised = Date.now();
		}));
		w.demandsAttentionChanged.connect(tells(() => arrived(w)));
		w.fullScreenChanged.connect(tells(() => stretched(w)));
		w.maximizedChanged.connect(tells(() => stretched(w)));
		// Someone has moved it on. But if the streamed monitor itself is gone, KWin has sent it home. And while we take it
		// out of full screen, it can pass the monitor it was on before.
		w.outputChanged.connect(tells(() => {
			if (leaving || here(w) || !target() || moved.get(id)?.waiting) return;
			moved.delete(id);
			gone(w);
		}));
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
		ago(launcherClosed), ago(usedHere), ago(info.since), tells(yes => {
			if (yes && known.has(info.id)) bring(w, minimized);
		}));
});

function remember(w, minimized) {
	const id = String(w.internalId), was = rect(w), state = { max: w.maximizeMode, full: w.fullScreen, tile: w.tile };
	// Asked for again, it still belongs where it came from. `free` is its place when it leaves that state.
	if (!moved.has(id)) moved.set(id, { w, home: w.output, was, free: was, desktops: [...w.desktops], minimized, state });
	return moved.get(id);
}

function bring(w, minimized) {
	// The main window takes its dialogs along.
	if (shape || !here(main(w))) w = main(w);
	remember(w, minimized);
	// Before it becomes active, or KWin switches the desktop for everyone.
	if (!onDesktop(w)) w.desktops = [workspace.currentDesktop];
	if (shape) show(w);
	else workspace.sendClientToScreen(w, target());
}

// Runs `then` once the window has done what it was asked, or after a second. Programs answer in their own time.
function settled(info, done, then) {
	const { w } = info, timer = new QTimer();
	let ticks = 0;
	info.waiting = true;
	timer.interval = 30;
	timer.timeout.connect(() => {
		if (!w.deleted && !done() && ++ticks < 33) return;
		timer.stop();
		info.waiting = false;
		if (!w.deleted) then();
	});
	timer.start();
}

// The lower right corner above the taskbar, because menus stay inside the monitor. It's larger for a window that can't be
// that small. Lumen streams whatever this says.
function show(w) {
	const area = workspace.clientArea(KWin.MaximizeArea, target(), workspace.currentDesktop), least = w.minSize;
	const scale = Math.max(1, least.width / shape.width, least.height / shape.height);
	// The encoder needs an even number of pixels, also on a monitor with a scale.
	const even = length => Math.round(length * target().devicePixelRatio) % 2 ? even(length - 1) : length;
	const width = even(Math.floor(Math.min(area.width, shape.width * scale)));
	const height = even(Math.floor(Math.min(area.height, shape.height * scale)));
	const next = { x: Math.floor(area.x + area.width) - width, y: Math.floor(area.y + area.height) - height, width, height };
	if (!part || !same(part, next)) look(next);
	shown = w;
	fit(w);
	for (const { w: dialog } of known.values()) if (dialog.transientFor == w) fit(dialog);
}

// A window of ours as the viewer left it. If it made the window full screen or maximized it, that needs the whole monitor.
function present(w) {
	const info = remember(w, w.minimized);
	if (!large(w) || info.waiting || !info.fitted) return show(w);
	shown = w;
	if (part) look(null);
}

function stretched(w) {
	if (!shape || w != shown || remember(w).waiting) return;
	if (large(w) ? part : !part) present(w);
}

// The window the phone shows was closed, minimized or moved on. It sees the one before it, or the whole monitor.
function gone(w) {
	if (!shape || w != shown) return;
	shown = null;
	const before = latest();
	if (before) present(main(before.w));
	else if (part) look(null);
}

function look(next) {
	const { x, y } = target().geometry;
	part = next;
	callDBus(HOST, "/", "org.lumen.Follow", "Part", ...(next ? [next.x - x, next.y - y, next.width, next.height] : [0, 0, 0, 0]));
}

function fit(w) {
	const info = remember(w, w.minimized), first = !info.fitted, from = rect(w);
	// Still leaving such a state, it takes its place after that.
	if (info.waiting) return;
	info.fitted = true;
	const place = () => {
		if (!part) return;
		// A dialog keeps its size, a window fills the part.
		const width = w.transientFor ? Math.min(w.width, part.width) : part.width;
		const height = w.transientFor ? Math.min(w.height, part.height) : part.height;
		w.frameGeometry = amid(part, width, height);
	};
	if (!large(w) && !w.tile) return place();
	w.minimized = false;
	settled(info, () => !large(w) && !w.tile && !same(w, from), () => {
		if (first) info.free = rect(w);
		place();
	});
	loosen(w);
}

// In these states a window doesn't take a place.
function loosen(w) {
	if (w.fullScreen) w.fullScreen = false;
	if (w.maximizeMode) w.setMaximize(false, false);
	if (w.tile) w.tile.unmanage(w);
}

// Windows in the part, their dialogs, and what their programs open.
function ours(w) {
	return !!w && (moved.has(String(w.internalId)) || ours(w.transientFor));
}
workspace.windowAdded.connect(tells(w => {
	if (!shape || !(w.normalWindow || w.dialog)) return;
	const sibling = [...moved.values()].some(info => info.w.pid == w.pid);
	if (ours(w.transientFor)) return fit(w);
	// One without focus wasn't opened by the viewer. An agent can use the same program.
	if (!sibling || !here(w) || !w.active) return;
	// A slide show or a film can start in full screen.
	remember(w).fitted = w.fullScreen;
	present(w);
}));
workspace.windowRemoved.connect(tells(gone));
workspace.windowActivated.connect(tells(w => {
	if (!shape) return;
	// KWin activates the next window before it removes the closed one.
	if (shown && shown.deleted) gone(shown);
	if (moved.has(String(w?.internalId)) && w != shown && !w.transientFor) present(w);
}));

// "Open apps": Lumen always has one question open, and its answer is the next order.
let waited = 0; // Half seconds, counted below.
function next(answer) {
	waited = 0;
	callDBus(HOST, "/", "org.lumen.Follow", "Next", answer, order => {
		let done = "failed";
		try {
			done = tells(obey)(...order.split("\t"));
		} finally {
			next(done);
		}
	});
}

function obey(what, ...names) {
	if (what == "list") return list();
	if (what == "part") return turn(...names);
	if (what == "front") return front();
	if (what != "start") return what && fetch(what);
	started = { names, since: Date.now() };
	return "ready";
}

// The window of ours that was used last.
function latest() {
	return [...known.values()].filter(({ w }) => ours(w) && !w.minimized && !w.deleted).sort((a, b) => a.used - b.used).pop();
}

// The phone's shape, or nothing for the whole monitor. Windows it has brought stay where they are.
function turn(width, height) {
	if (shape && shape.width == width && shape.height == height) return "turned";
	shape = width ? { width: +width, height: +height } : null;
	part = null;
	if (shape && latest()) present(main(latest().w));
	return "turned";
}

// The viewer touched the phone while another window was active. Only then does its own come to the front again.
function front() {
	const own = latest(), stack = workspace.stackingOrder;
	if (!part || !own) return "gone";
	const over = w => !ours(w) && (w.normalWindow || w.dialog) && here(w) && onDesktop(w) && !w.minimized
		&& w.x < part.x + part.width && w.x + w.width > part.x && w.y < part.y + part.height && w.y + w.height > part.y;
	// Someone at the desk may have changed the desktop, too.
	const covered = !onDesktop(own.w) || stack.slice(stack.indexOf(own.w) + 1).some(over);
	fetch(own.number);
	return [covered ? "covered" : "clear", know(main(own.w)).number].join(" ");
}

// Its first window that opens or wants to come to the front belongs here, wherever KWin puts it.
function arrived(w) {
	if (!w || !w.normalWindow || ago(started.since) > 20000) return;
	const names = [w.desktopFileName, w.resourceClass].map(name => String(name).toLowerCase());
	if (!started.names.some(name => name && names.includes(name.toLowerCase()))) return;
	started.since = 0;
	fetch(know(w).number);
}
workspace.windowAdded.connect(tells(arrived));
workspace.windowActivated.connect(tells(arrived));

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
	const away = !here(w) || !onDesktop(w) || shape && !moved.has(String(w.internalId));
	if (away) bring(w, w.minimized);
	else if (shape) show(main(w));
	w.minimized = false;
	workspace.activeWindow = w;
	return away ? "moved" : "here";
}
next("");

function goHome(info) {
	const { w, home, was, free, desktops, state: { max, full, tile } } = info;
	if (!workspace.screens.includes(home)) return; // Unplugged.
	// A dialog that opened here has already gone home with its main window. It may still have the size it had in the part.
	if (w.transientFor && !here(w) && home.name == TARGET) {
		const above = main(w), place = moved.get(String(above.internalId)) || { was: rect(above), desktops: above.desktops };
		info.desktops = place.desktops;
		if (info.fitted) w.frameGeometry = amid(place.was, was.width, was.height);
		return;
	}
	if (!info.fitted) {
		// It keeps what the viewer has made of it.
		if (!here(w)) return;
		workspace.sendClientToScreen(w, home);
		if (!large(w) && !w.tile) w.frameGeometry = was;
		return;
	}
	if (w.maximizeMode == max && w.fullScreen == full && !w.tile == !tile && same(w, was)) return;
	// Hidden meanwhile, it wouldn't take its old size.
	if (!sized(w, was)) {
		info.minimized = info.minimized || w.minimized;
		w.minimized = false;
		if (!onDesktop(w)) w.desktops = [workspace.currentDesktop];
	}
	settled(info, () => w.output == home && !large(w) && sized(w, free), () => {
		if (max) w.setMaximize(!!(max & 1), !!(max & 2));
		if (full) w.fullScreen = true;
		if (!tile) return;
		w.desktops = desktops;
		tile.manage(w);
	});
	loosen(w);
	workspace.sendClientToScreen(w, home); // Its dialogs go along.
	w.frameGeometry = free;
	// Fitted only after it had come here, it was never free at home.
	workspace.sendClientToScreen(w, home);
}

const alive = new QTimer();
alive.interval = 500;
alive.timeout.connect(() => callDBus("org.freedesktop.DBus", "/", "org.freedesktop.DBus", "NameHasOwner", HOST, yes => {
	if (yes) {
		// After 25 seconds KWin has dropped the question without a word, and no late answer comes any more: Lumen stood still.
		if (++waited > 52) next("");
		return;
	}
	if (!leaving++) {
		alive.interval = 100;
		shape = part = null;
	}
	// Hidden before it has its old size back, a window would keep the size it had here. Slow programs take a while.
	// After 2 seconds it's hidden anyway, because Lumen's next script waits no longer than 3 for this one.
	for (const [id, info] of moved) {
		if (!info.leaves && !info.waiting) {
			info.leaves = true;
			goHome(info);
		}
		const { w, was, free, desktops, state } = info;
		// KWin tiles a window on another desktop only when that is shown.
		const goal = state.tile && !desktops.includes(workspace.currentDesktop) ? free : was;
		if ((info.waiting || !sized(w, goal)) && leaving < 20) continue;
		w.desktops = desktops;
		if (info.minimized) w.minimized = true;
		moved.delete(id);
	}
	if (moved.size) return;
	alive.stop();
	callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", "lumen-follow");
}));
alive.start();
