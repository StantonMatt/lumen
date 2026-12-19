"""Run the real wallet adapter against a private service with activation disabled."""
import dbus
import dbus.service
import dbus.mainloop.glib
from gi.repository import GLib
import subprocess
import sys

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
if bus.name_has_owner("org.kde.kwalletd6") or "org.kde.kwalletd6" in bus.list_activatable_names():
    sys.exit("Use a private test bus")
name = dbus.service.BusName("org.kde.kwalletd6", bus=bus, do_not_queue=True)
def method(args, result):
    return dbus.service.method("org.kde.KWallet", in_signature=args, out_signature=result, byte_arrays=True)

class Wallet(dbus.service.Object):
    entries = {"desktop": b"legacy", "other": b"unrelated"}
    opened = False
    created = False
    failure = ""
    def valid(self, handle, folder, app):
        assert self.opened and handle == 71 and folder == app == "Lumen"

    @method("", "s")
    def networkWallet(self):
        return "fake"

    @method("sxs", "i")
    def open(self, wallet, wid, app):
        assert not self.opened and wallet == "fake" and wid == 0 and app == "Lumen"
        if self.failure == "deny":
            return -1
        self.opened = True
        return 71

    @method("ibs", "i")
    def close(self, handle, force, app):
        self.valid(handle, app, app)
        assert not force
        self.opened = False
        return 0

    @method("is", "")
    def sync(self, handle, app):
        self.valid(handle, app, app)

    @method("iss", "b")
    def hasFolder(self, handle, folder, app):
        self.valid(handle, folder, app)
        return self.created

    @method("iss", "b")
    def createFolder(self, handle, folder, app):
        self.valid(handle, folder, app)
        assert not self.created
        self.created = True
        return True

    @method("iss", "as")
    def entryList(self, handle, folder, app):
        self.valid(handle, folder, app)
        assert self.created
        if self.failure == "list":
            raise dbus.DBusException("unavailable")
        return list(self.entries)

    @method("isss", "b")
    def hasEntry(self, handle, folder, key, app):
        self.valid(handle, folder, app)
        return key in self.entries

    @method("isss", "ay")
    def readEntry(self, handle, folder, key, app):
        self.valid(handle, folder, app)
        assert key.startswith(("desktop:", "pending:"))
        return dbus.ByteArray(self.entries.get(key, b''))

    @method("issays", "i")
    def writeEntry(self, handle, folder, key, value, app):
        self.valid(handle, folder, app)
        assert key.startswith(("desktop:", "pending:"))
        if self.failure == "write":
            raise dbus.DBusException("unavailable")
        if self.failure == "status":
            return -1
        if self.failure != "noop":
            self.entries[key] = bytes(value)
        return 0

    @method("isss", "i")
    def removeEntry(self, handle, folder, key, app):
        self.valid(handle, folder, app)
        assert key.startswith(("desktop:", "pending:"))
        if self.failure == "remove" or key not in self.entries:
            return -1
        del self.entries[key]
        return 0

    @method("s", "b")
    def fixture(self, action):
        assert self.entries["desktop"] == b"legacy" and self.entries["other"] == b"unrelated"
        self.failure = action
        if action == "mismatch":
            self.entries["desktop:Z"] = self.entries["desktop:Ab1"]
        elif action == "truncate":
            self.entries["desktop:Z"] = self.entries["desktop:Ab1"][:-1]
        elif action == "malformed":
            self.entries["desktop:Z"] = b"broken"
        elif action == "clearZ":
            del self.entries["desktop:Z"]
        elif action == "clean":
            return not any(k.startswith("pending:") for k in self.entries)
        elif action == "staged":
            return "pending:Ab1" in self.entries
        return True

service = Wallet(name, "/modules/kwalletd6")
child = subprocess.Popen(sys.argv[1:])
loop = GLib.MainLoop()
def poll():
    if child.poll() is None:
        return True
    loop.quit()
    return False
GLib.timeout_add(20, poll)
loop.run()
sys.exit(child.returncode)
