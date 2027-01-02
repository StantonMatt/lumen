#pragma once

// What the viewer's windows and the host's question (ask.cpp) are drawn with.
#include <QApplication>
#include <QPalette>
#include <QPixmap>

class QPainter;
class QPushButton;

enum class Kind { Desktop, Laptop, Phone };
// The state of a computer shows in its little screen: its landscape, half of it while connecting, a person while somebody
// uses it, nothing if it can't be opened, a plus if it's not paired yet. The frame says whose it is: this device's (here) or another one's.
enum class Look { Lit, Unknown, Off, Used, Waiting, Lost, Found };
enum class Tone { Here, There, Notice, Stop, Quiet };
QColor tone(Tone which, bool dark = QApplication::palette().base().color().lightness() < 128);
QPixmap monitor(Kind kind, Look look = Look::Lit, bool here = false, int face = -1, bool dark = QApplication::palette().base().color().lightness() < 128);
QPushButton *button(const QString &text, bool primary = false);
void ringed(QWidget *control, double radius = 4); // Shows where the keyboard is, once somebody has pressed Tab.
QWidget *ringAround(QWidget *control, double radius = 4); // The same, for what is chosen without having the keyboard.
bool marked(const QWidget *control); // Whether its ring can be seen.
QWidget *devices(Kind other, Look look, bool lock, bool waits, bool asked = false); // Asked: the other one comes first.
QString clockTime(qint64 seconds);
QString breakable(const QString &name); // The whole name can be seen, however long: it breaks at its hyphens, and inside long parts.
qint64 now(); // In milliseconds, from the first call.
// Every change takes 200 ms, quick at first and then settling. How far one is that began then.
double moved(qint64 since);
void next(QWidget *widget); // Draws it again with the screen's next picture. Only what still moves asks for that.
// Fills the area, cutting off what is too much but not the sun. That can stand higher (up, 0 to 1) and glow.
enum class Part { All, Sky, Sun, Front };
void paintFace(QPainter &p, const QRectF &area, int face, Part part = Part::All, double up = 0, double glow = 0);
void paintMonitor(QPainter &p, Kind kind, Look look, bool here, int face, bool dark); // 48 by 36.
