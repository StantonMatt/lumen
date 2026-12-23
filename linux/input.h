#pragma once

#include <QRect>
#include <functional>
#include <optional>
#include <set>

class QEvent;
class QKeyEvent;

class Input {
public:
    explicit Input(std::function<void(int, int, int, int)> send);
    bool key(QKeyEvent *event);
    bool pointer(QEvent *event, const QRect &video);
    void leave(QPoint position, const QRect &video);
    void release();

private:
    void press(int code);
    void pressModifiers();

    std::function<void(int, int, int, int)> send;
    std::set<int> modifiers;
    std::set<int> held;
    Qt::MouseButtons buttons;
    bool inPicture = false;
    std::optional<bool> caps;
};
