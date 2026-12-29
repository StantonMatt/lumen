#pragma once

#include <QRect>
#include <QTimer>
#include <array>
#include <deque>
#include <functional>
#include <optional>
#include <set>

class QEvent;
class QKeyEvent;

class Input {
public:
    explicit Input(std::function<void(int, int, int, int)> sink, bool phone = false);
    bool key(QKeyEvent *event);
    bool type(const QString &text);
    void tap(int code);
    bool pointer(QEvent *event, const QRect &video);
    void leave(QPoint position, const QRect &video);
    void release();

private:
    void send(int kind, int a, int b, int c);
    void flow();
    void press(int code);
    void pressModifiers();

    std::function<void(int, int, int, int)> sink;
    const bool phone;
    std::deque<std::array<int, 4>> waiting;
    QTimer pace;
    std::set<int> modifiers;
    std::set<int> held;
    Qt::MouseButtons buttons;
    bool inPicture = false;
    std::optional<QPointF> last; // Where the mouse was, and its latest step.
    QPointF step;
    std::optional<bool> caps;
};
