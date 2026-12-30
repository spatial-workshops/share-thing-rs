#!/usr/bin/python3
"""The parts of a desktop that ShareThing talks to, for tests: dark mode, notifications, and the panel.

Usage: fake-desktop.py FOLDER

Dark mode is on while FOLDER/dark exists. Notifications are written to FOLDER/notifications, one per line, and
clicked when FOLDER/click-notification appears. The panel's icon is clicked when FOLDER/click-icon appears.
"""

import pathlib
import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
folder = pathlib.Path(sys.argv[1])
bus = dbus.SessionBus()
SETTINGS = "org.freedesktop.portal.Settings"
NOTIFICATIONS = "org.freedesktop.Notifications"
WATCHER = "org.kde.StatusNotifierWatcher"


class Portal(dbus.service.Object):
    is_dark = False

    def scheme(self):
        return dbus.UInt32(1 if self.is_dark else 2, variant_level=1)

    @dbus.service.method(SETTINGS, in_signature="ss", out_signature="v")
    def Read(self, namespace, key):
        if (namespace, key) != ("org.freedesktop.appearance", "color-scheme"):
            raise dbus.DBusException(name="org.freedesktop.portal.Error.NotFound")
        return dbus.UInt32(self.scheme(), variant_level=2)

    @dbus.service.signal(SETTINGS, signature="ssv")
    def SettingChanged(self, namespace, key, value):
        pass


class Notifications(dbus.service.Object):
    last = 0

    @dbus.service.method(NOTIFICATIONS, in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app, replaces, icon, title, body, actions, hints, timeout):
        self.last += 1
        with open(folder / "notifications", "a") as log:
            log.write(f"{title}: {body}\n")
        return self.last

    @dbus.service.method(NOTIFICATIONS, in_signature="u")
    def CloseNotification(self, id):
        self.NotificationClosed(id, 3)

    @dbus.service.method(NOTIFICATIONS, out_signature="as")
    def GetCapabilities(self):
        return ["actions", "body"]

    @dbus.service.method(NOTIFICATIONS, out_signature="ssss")
    def GetServerInformation(self):
        return "test", "test", "1", "1.2"

    @dbus.service.signal(NOTIFICATIONS, signature="uu")
    def NotificationClosed(self, id, reason):
        pass

    @dbus.service.signal(NOTIFICATIONS, signature="us")
    def ActionInvoked(self, id, action):
        pass


class Watcher(dbus.service.Object):
    item = None

    @dbus.service.method(WATCHER, in_signature="s", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, service, sender):
        name, path = (sender, service) if service.startswith("/") else (service, "/StatusNotifierItem")
        self.item = dbus.Interface(bus.get_object(name, path), "org.kde.StatusNotifierItem")

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        return {"IsStatusNotifierHostRegistered": True, "ProtocolVersion": 0}[name]

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return {"IsStatusNotifierHostRegistered": True, "ProtocolVersion": 0}


names = [dbus.service.BusName(name, bus) for name in ("org.freedesktop.portal.Desktop", NOTIFICATIONS, WATCHER)]
portal = Portal(bus, "/org/freedesktop/portal/desktop")
notifications = Notifications(bus, "/org/freedesktop/Notifications")
watcher = Watcher(bus, "/StatusNotifierWatcher")


def is_asked(name):
    path = folder / name
    if not path.exists():
        return False
    path.unlink()
    return True


def look():
    is_dark = (folder / "dark").exists()
    if is_dark != portal.is_dark:
        portal.is_dark = is_dark
        portal.SettingChanged("org.freedesktop.appearance", "color-scheme", portal.scheme())
    if is_asked("click-notification"):
        notifications.ActionInvoked(notifications.last, "default")
    if watcher.item and is_asked("click-icon"):
        watcher.item.Activate(0, 0, reply_handler=lambda: None, error_handler=print)
    return True


GLib.timeout_add(100, look)
GLib.MainLoop().run()
