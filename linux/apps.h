#pragma once

#include <QDeadlineTimer>
#include <QLabel>
#include <QLineEdit>
#include <QListWidget>
#include <QMap>
#include <QPixmap>
#include <QPushButton>
#include <functional>
#include <optional>
#include <set>

// What "Open apps" shows: the other computer's windows by where they are, or the programs it can start. As in mac/Apps.swift.
// Titles are private. Only the open list holds them, and nothing here may log, save or pass them on.
struct AppList {
    struct Row {
        int key; // A window's number, from 65536 a program to start. Negative for a heading.
        int program = -1;
        QString name, title, below, beside;
        bool active = false, alert = false, waits = false, failed = false;
        int place = 0; // Where it is, and the monitors to show for that.
        std::set<int> monitors;
        bool operator==(const Row &) const = default;
    };
    static constexpr int here = -1, elsewhere = 256; // Places besides the monitors, which count from the left.

    void read(int kind, const QByteArray &data);
    void search(const QString &text);
    void turn();
    void move(int step);
    void choose(int row);
    std::optional<std::pair<int, int>> pick();
    std::pair<bool, QString> answer(int request, int id, int code);
    QList<std::pair<qsizetype, qsizetype>> marks(const QString &text) const;
    bool turns() const { return !locked && (starts || starting); } // Whether the button leads to the programs or back.
    QString nothing() const;

    bool starts = false; // Programs, if the computer offers it.
    bool starting = false;
    QList<Row> rows;
    int chosen = -1; // The row for Return. The button below the rows comes after the last one.
    int monitors = 0;
    QString query;

private:
    void refresh(bool moving = false);
    QString name(int place) const;
    QList<int> stops() const;
    bool locked = false;
    std::optional<QList<Row>> told[2]; // What the computer sent: windows, and programs to start.
    std::optional<std::pair<int, QString>> asked; // The last request. Typing on doesn't undo it.
};

// The list below its button, inside the window with the picture. Everything it knows goes with it when it closes.
class Apps : public QWidget {
public:
    Apps(QWidget *window, QPushButton *button);
    std::function<void(int, int)> send;
    std::function<void(QString)> say;
    std::function<void()> closed;
    void offer(int what); // Zero: the computer is gone, or can't.
    void toggle();
    void dismiss(bool byMouse = false);
    void receive(int kind, const QByteArray &data);
    bool open() const { return !isHidden(); }
    bool quiet() const { return !calm.hasExpired(); } // The rest of a double click on a row must not land on the picture.
    AppList list;
    QLineEdit *field;
    QListWidget *view;
    QPixmap icon(int program, const QString &name);

protected:
    bool eventFilter(QObject *, QEvent *) override;
    void paintEvent(QPaintEvent *) override;

private:
    void change(const std::function<void()> &step, bool follow = false);
    void pick(bool byMouse = false);
    void turn();
    void place();
    QPushButton *button, *other;
    QWidget *ring = nullptr; // Around the button below, while it is chosen.
    QLabel *none, *verb;
    QMap<int, QPixmap> icons; // By program.
    std::set<int> coming;
    int offered = 0, tall = 300; // It opens before the computer answers, as high as last time.
    int pressed = -1;
    QDeadlineTimer calm;
};
