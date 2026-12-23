#include "input.h"

#include <QKeyEvent>
#include <QMouseEvent>
#include <QWheelEvent>
#include <algorithm>
#include <linux/input-event-codes.h>
#include <utility>

Input::Input(std::function<void(int, int, int, int)> send) : send(std::move(send)) {}

void Input::release()
{
    send(5, 0, 0, 0);
    held.clear();
    modifiers.clear();
    buttons = {};
    inPicture = false;
    caps.reset();
}

void Input::press(int code)
{
    if (held.insert(code).second)
        send(3, code, 1, 0);
}

void Input::pressModifiers()
{
    for (int code : modifiers)
        press(code);
}

// Match native_key in src/input.rs. Leave media, power and unsupported keys local.
static bool supported(int code)
{
    return (code >= 1 && code <= 69) || (code >= 71 && code <= 83)
        || (code >= 86 && code <= 89) || (code >= 96 && code <= 98)
        || code == 100 || (code >= 102 && code <= 111) || code == 117
        || (code >= 121 && code <= 127) || (code >= 183 && code <= 190);
}

bool Input::key(QKeyEvent *event)
{
    // Qt Wayland passes XKB keycodes (evdev + 8), independent of the active layout.
    const int code = int(event->nativeScanCode() - 8);
    if (!supported(code))
        return false;
    if (event->isAutoRepeat())
        return true; // The remote desktop generates repeats while held.
    if (event->type() == QEvent::KeyRelease) {
        modifiers.erase(code);
        if (held.erase(code))
            send(3, code, 0, 0);
        return true;
    }
    if (event->type() != QEvent::KeyPress)
        return false;

    // KWin can consume the rest of a shortcut. Only forward modifiers with
    // a remote action, and never reconstruct keys held through a focus loss.
    switch (code) {
    case KEY_LEFTCTRL:
    case KEY_RIGHTCTRL:
    case KEY_LEFTSHIFT:
    case KEY_RIGHTSHIFT:
    case KEY_LEFTALT:
    case KEY_RIGHTALT:
    case KEY_LEFTMETA:
    case KEY_RIGHTMETA:
        modifiers.insert(code);
        return true;
    }

    // XKB Lock is bit 1. Reconcile on the first remote key after focus and
    // after a lock change. Caps itself still travels as a physical key.
    const bool locked = event->nativeModifiers() & 2;
    if (caps != locked && !held.contains(KEY_CAPSLOCK)) {
        caps = locked;
        send(3, KEY_CAPSLOCK, locked, 1);
    }

    // Fence both paste chords. Keep Ctrl+C raw so a terminal receives SIGINT.
    if (code == KEY_V && (modifiers.contains(KEY_LEFTCTRL) || modifiers.contains(KEY_RIGHTCTRL))
        && std::ranges::all_of(modifiers, [](int key) {
            return key == KEY_LEFTCTRL || key == KEY_RIGHTCTRL || key == KEY_LEFTSHIFT || key == KEY_RIGHTSHIFT;
        })) {
        send(6, code, modifiers.contains(KEY_LEFTSHIFT) || modifiers.contains(KEY_RIGHTSHIFT), 0);
    } else {
        pressModifiers();
        press(code);
    }
    return true;
}

static int normalize(double value, int size)
{
    // Qt positions are fractional and the far edge is exclusive.
    if (value < 1) return 0;
    if (value >= size - 1) return 65535;
    return qRound(value / size * 65535);
}

void Input::leave(QPoint position, const QRect &video)
{
    if (!std::exchange(inPicture, false) || buttons || video.isEmpty()) return;
    // Wayland can only report the last point inside the window on Leave.
    if (video.contains(position)) {
        const int left = position.x() - video.left(), right = video.right() - position.x();
        const int top = position.y() - video.top(), bottom = video.bottom() - position.y();
        const int nearest = std::min({left, right, top, bottom});
        if (nearest > 12) return; // An overlay can cause Leave in the middle of the picture.
        if (nearest == left) position.setX(video.left());
        else if (nearest == right) position.setX(video.right());
        else if (nearest == top) position.setY(video.top());
        else position.setY(video.bottom());
    }
    send(1, normalize(position.x() - video.left(), video.width()),
         normalize(position.y() - video.top(), video.height()), 0);
}

bool Input::pointer(QEvent *event, const QRect &video)
{
    switch (event->type()) {
    case QEvent::MouseMove:
    case QEvent::MouseButtonPress:
    case QEvent::MouseButtonDblClick:
    case QEvent::MouseButtonRelease:
    case QEvent::Wheel:
        break;
    default:
        return false;
    }
    if (video.isEmpty()) {
        inPicture = false;
        if (buttons)
            release();
        return false;
    }

    const auto *point = static_cast<QSinglePointEvent *>(event);
    const QPointF pos = point->position() - video.topLeft();
    const bool inside = pos.x() >= 0 && pos.y() >= 0
        && pos.x() < video.width() && pos.y() < video.height();
    const bool leaving = std::exchange(inPicture, inside) && event->type() == QEvent::MouseMove;
    if (!inside && !buttons && !leaving)
        return false;
    const int x = normalize(pos.x(), video.width());
    const int y = normalize(pos.y(), video.height());

    if (event->type() == QEvent::MouseMove) {
        if (point->buttons() && !buttons)
            return false; // Drag began outside the video.
        if (buttons)
            pressModifiers();
        send(1, x, y, 0);
        return true;
    }
    if (event->type() == QEvent::Wheel) {
        const auto *wheel = static_cast<QWheelEvent *>(event);
        QPoint delta = wheel->angleDelta();
        if (!inside || delta.isNull())
            return false;
        // Undo Qt Wayland's Alt swap before forwarding Alt. Lumen expects positive up and right.
        if (wheel->modifiers() & Qt::AltModifier)
            delta = delta.transposed();
        pressModifiers();
        send(4, std::clamp(delta.y(), -32768, 32767), -std::clamp(delta.x(), -32767, 32768),
             int((quint32(x) << 16) | quint32(y)));
        return true;
    }

    const auto button = point->button();
    int code;
    switch (button) {
    case Qt::LeftButton: code = 1; break;
    case Qt::MiddleButton: code = 2; break;
    case Qt::RightButton: code = 3; break;
    default: return false;
    }
    const bool down = event->type() != QEvent::MouseButtonRelease;
    if ((down && !inside) || buttons.testFlag(button) == down)
        return false;
    pressModifiers();
    buttons.setFlag(button, down);
    send(2, x, y, code | (down ? 0x100 : 0));
    return true;
}
