#include "apps.h"
#include "home.h"
#include <QAccessible>
#include <QHBoxLayout>
#include <QMouseEvent>
#include <QPainter>
#include <QScrollBar>
#include <QStyledItemDelegate>
#include <QVBoxLayout>
#include <algorithm>

// Without case, accents and width. from: where each letter of the result comes from.
static QString fold(const QString &text, QList<qsizetype> *from = nullptr)
{
    QString out;
    for (qsizetype i = 0; i < text.size(); ++i) {
        const auto count = text[i].isHighSurrogate() && i + 1 < text.size() ? 2 : 1;
        for (auto c : text.mid(i, count).normalized(QString::NormalizationForm_KD)) {
            if (c.category() == QChar::Mark_NonSpacing) continue;
            out += c.toCaseFolded();
            if (from) from->append(i);
        }
        i += count - 1;
    }
    return out;
}

// Where each typed word is, -1 if nowhere.
QList<std::pair<qsizetype, qsizetype>> AppList::marks(const QString &text) const
{
    const auto words = query.split(' ', Qt::SkipEmptyParts);
    if (words.isEmpty()) return {};
    QList<qsizetype> from;
    const auto plain = fold(text, &from);
    from.append(text.size());
    QList<std::pair<qsizetype, qsizetype>> all;
    for (const auto &word : words) {
        const auto letters = fold(word);
        const auto at = plain.indexOf(letters);
        if (at < 0) all.append({-1, 0});
        else all.append({from[at], from[at + letters.size()] - from[at]});
    }
    return all;
}

// Windows (1) or programs to start (2), in the layout of protocol/src/apps.rs. The library has checked it.
void AppList::read(int kind, const QByteArray &data)
{
    qsizetype at = 0;
    auto byte = [&] { return int(uchar(data[at++])); };
    auto id = [&] { const int high = byte(); return high << 8 | byte(); };
    auto text = [&] { const int count = byte(); at += count; return QString::fromUtf8(data.mid(at - count, count)); };
    QList<Row> all;
    const bool before = locked;
    if (kind == 2) {
        while (at < data.size()) {
            const int program = id();
            const auto name = text();
            all.append(Row{.key = 65536 + program, .program = program, .name = name, .title = name, .below = {}, .beside = {}, .monitors = {}});
        }
    } else if (locked = byte() & 1; !locked) {
        monitors = byte();
        const int seen = byte();
        QMap<int, QString> programs;
        for (int left = id(); left > 0; --left) { const int program = id(); programs[program] = text(); }
        while (at < data.size()) {
            Row row{.key = id(), .program = id(), .name = {}, .title = {}, .below = {}, .beside = {}, .monitors = {}};
            const int monitor = byte(), flags = byte();
            const auto title = text();
            row.name = programs[row.program];
            row.title = title.isEmpty() ? row.name : title;
            QStringList below;
            if (!title.isEmpty()) below << row.name;
            if (flags & 1) below << "Minimized";
            row.below = below.join(" · ");
            row.active = flags & 4;
            row.alert = flags & 8;
            row.place = flags & 2 ? elsewhere : monitor == seen ? here : monitor;
            row.monitors = {monitor};
            all.append(row);
        }
    }
    told[kind == 2] = all;
    refresh(locked != before);
}

QString AppList::name(int place) const
{
    return place == here ? "Here" : place == elsewhere ? "Other desktop" : place == 0 ? "Left" : place == monitors - 1 ? "Right" : "Center";
}

// Rows never move under the pointer. A change that would move them waits for the next letter or page.
void AppList::refresh(bool moving)
{
    const bool plain = query.trimmed().isEmpty();
    QList<Row> next;
    if (!locked && told[starting])
        for (const auto &row : *told[starting])
            if (std::ranges::none_of(marks(row.title + " " + row.name), [](auto mark) { return mark.first < 0; })) next.append(row);
    if (!starting && plain) {
        QMap<int, QList<Row>> places;
        for (const auto &row : std::as_const(next)) places[row.place].append(row);
        next.clear();
        for (const auto &[place, group] : places.asKeyValueRange()) {
            Row head{.key = -2 - place, .name = {}, .title = name(place) + (place >= 0 && place < elsewhere ? " monitor" : ""),
                     .below = {}, .beside = {}, .place = place, .monitors = {}};
            for (const auto &row : group) head.monitors.insert(row.monitors.begin(), row.monitors.end());
            next.append(head);
            next.append(group);
        }
    } else if (!starting) {
        for (auto &row : next) row.beside = name(row.place);
    }
    if (moving || rows.isEmpty()) {
        rows = next;
        const auto places = stops();
        chosen = places.isEmpty() ? -1 : places.first();
        // Return alone brings the window that was used last somewhere else. If all are here, not the one in use.
        if (!starting && plain && told[0]) {
            auto best = std::ranges::find_if(*told[0], [](auto &row) { return row.place != here; });
            if (best == told[0]->end()) best = std::ranges::find_if(*told[0], [](auto &row) { return !row.active; });
            if (best != told[0]->end())
                for (int i = 0; i < rows.size(); ++i) if (rows[i].key == best->key) chosen = i;
        }
    } else {
        for (auto &old : rows) {
            if (old.waits || old.failed) continue;
            const auto now = std::ranges::find(next, old.key, &Row::key);
            if (now != next.end()) old = *now;
        }
    }
}

QList<int> AppList::stops() const
{
    QList<int> all;
    if (!told[starting]) return all;
    for (int i = 0; i < rows.size(); ++i) if (rows[i].key >= 0) all.append(i);
    if (turns()) all.append(int(rows.size()));
    return all;
}

// What to say in place of rows, if anything.
QString AppList::nothing() const
{
    if (locked) return "The desktop is locked";
    if (!rows.isEmpty() || !told[starting]) return {};
    return query.trimmed().isEmpty() ? "No open apps" : "No matches";
}

void AppList::search(const QString &text)
{
    query = text;
    refresh(true);
}

// What was typed stays if nothing here has that name.
void AppList::turn()
{
    if (!rows.isEmpty()) query.clear();
    starting = !starting;
    refresh(true);
}

void AppList::move(int step)
{
    const auto places = stops();
    const auto at = places.indexOf(chosen);
    if (at >= 0) chosen = places[(at + step + places.size()) % places.size()];
}

void AppList::choose(int row) { if (stops().contains(row)) chosen = row; }

// What to ask the computer for. The same row waits for its answer first.
std::optional<std::pair<int, int>> AppList::pick()
{
    if (chosen < 0 || chosen >= rows.size()) return {};
    auto &row = rows[chosen];
    if (row.waits && asked && asked->first == row.key) return {};
    if (starting || row.failed) row.beside = starting ? "Starting…" : "";
    row.waits = true;
    row.failed = false;
    asked = {row.key, row.name};
    return std::pair(1 + (row.key >> 16), row.key & 65535);
}

// Whether the list has done its work, and what to say about it.
std::pair<bool, QString> AppList::answer(int request, int id, int code)
{
    if (!asked || asked->first != ((request - 1) << 16) + id) return {false, {}};
    if (code < 2) return {true, code == 1 ? QString() : asked->second + (request == 1 ? " moved here" : " started")};
    const QString text = request == 2 ? "Couldn’t start" : code == 2 ? "Already closed" : "Couldn’t move";
    for (auto &row : rows) if (row.key == asked->first) {
        row.beside = text;
        row.waits = false;
        row.failed = true;
    }
    return {false, text};
}

static QColor mix(const QColor &a, const QColor &b, double part)
{
    return QColor::fromRgbF(a.redF() + (b.redF() - a.redF()) * part, a.greenF() + (b.greenF() - a.greenF()) * part, a.blueF() + (b.blueF() - a.blueF()) * part);
}

static int high(const AppList::Row &row) { return row.key < 0 ? 28 : row.below.isEmpty() ? 36 : 42; }

class AppRows : public QStyledItemDelegate {
public:
    explicit AppRows(Apps *apps) : QStyledItemDelegate(apps), apps(apps) {}
private:
    QSize sizeHint(const QStyleOptionViewItem &, const QModelIndex &index) const override
    {
        return {100, index.row() < apps->list.rows.size() ? high(apps->list.rows[index.row()]) : 0};
    }
    void paint(QPainter *p, const QStyleOptionViewItem &option, const QModelIndex &index) const override
    {
        if (index.row() >= apps->list.rows.size()) return;
        const auto &row = apps->list.rows[index.row()];
        auto colors = apps->palette(); // The view's own has no ground, and pale colours for a heading.
        colors.setCurrentColorGroup(QPalette::Active);
        const bool chosen = apps->list.chosen == index.row();
        const auto quiet = colors.color(QPalette::PlaceholderText);
        QRect box = option.rect;
        p->save();
        p->setRenderHint(QPainter::Antialiasing);
        auto font = option.font;
        font.setPixelSize(11);
        font.setWeight(QFont::DemiBold);
        if (row.key < 0) { // The monitors from left to right. The one that is shown is filled, and where these windows are is strong.
            const auto color = tone(Tone::There);
            auto weak = color;
            weak.setAlphaF(.2);
            double x = box.x() + 8.5;
            const double y = box.y() + 12.5;
            for (int i = 0; i < apps->list.monitors; ++i, x += 11) {
                const bool lit = row.monitors.contains(i);
                auto line = color;
                line.setAlphaF(lit ? 1 : .45);
                p->setPen(QPen(line, lit ? 1.4 : 1));
                p->setBrush(!lit ? Qt::NoBrush : QBrush(row.place == AppList::here ? color : weak));
                p->drawRoundedRect(QRectF(x, y, 9, 7), 1.5, 1.5);
            }
            p->setFont(font);
            p->setPen(quiet);
            p->drawText(box.adjusted(int(x) - box.x() + 7, 4, 0, 0), Qt::AlignVCenter | Qt::AlignLeft, row.title);
            return p->restore();
        }
        if (chosen) {
            const auto light = colors.color(QPalette::Highlight);
            p->setPen(light);
            p->setBrush(mix(colors.color(QPalette::Window), light, .28));
            p->drawRoundedRect(QRectF(box).adjusted(.5, .5, -.5, -.5), 4, 4);
        }
        const QRect picture(box.x() + 8, box.center().y() - 13, 28, 28);
        p->setRenderHint(QPainter::SmoothPixmapTransform);
        if (const auto icon = apps->icon(row.program, row.name); !icon.isNull()) p->drawPixmap(picture, icon);
        if (row.alert) {
            p->setPen(QPen(colors.color(QPalette::Window), 1.5));
            p->setBrush(tone(Tone::Notice));
            p->drawEllipse(QRectF(picture.right() - 7, picture.bottom() - 7, 10, 10));
        }
        QRect room = box.adjusted(46, 0, -8, 0);
        font.setWeight(QFont::Normal);
        font.setPixelSize(12);
        if (!row.beside.isEmpty()) {
            p->setFont(font);
            p->setPen(row.failed ? tone(Tone::Stop) : quiet);
            p->drawText(room, Qt::AlignVCenter | Qt::AlignRight, row.beside);
            room.setRight(room.right() - QFontMetrics(font).horizontalAdvance(row.beside) - 10);
        }
        const QRect top = row.below.isEmpty() ? room : QRect(room.x(), box.y() + 4, room.width(), 18);
        if (!row.below.isEmpty()) {
            p->setFont(font);
            p->setPen(quiet);
            p->drawText(QRect(room.x(), box.y() + 21, room.width(), 17), Qt::AlignVCenter | Qt::AlignLeft,
                        QFontMetrics(font).elidedText(row.below, Qt::ElideRight, room.width()));
        }
        font.setPixelSize(13);
        font.setWeight(QFont::DemiBold);
        const QFontMetrics metrics(font);
        auto title = row.title;
        if (metrics.horizontalAdvance(title) > top.width())
            for (auto [at, count] : apps->list.marks(title))
                if (at > 20) { // It loses its end, and the match with it. So begin shortly before that.
                    title = "…" + title.mid(at - 12);
                    break;
                } else if (at >= 0) break;
        title = metrics.elidedText(title, Qt::ElideRight, top.width());
        p->setFont(font);
        p->setPen(colors.color(QPalette::WindowText));
        p->drawText(top, Qt::AlignVCenter | Qt::AlignLeft, title);
        if (!chosen) for (auto [at, count] : apps->list.marks(title)) {
            if (at < 0) continue;
            const int left = metrics.horizontalAdvance(title.left(at));
            p->setPen(colors.color(QPalette::Link));
            p->setClipRect(QRect(top.x() + left, top.y(), metrics.horizontalAdvance(title.left(at + count)) - left, top.height()));
            p->fillRect(top, colors.color(QPalette::Window));
            p->drawText(top, Qt::AlignVCenter | Qt::AlignLeft, title);
            p->setClipping(false);
        }
        p->restore();
    }
    Apps *const apps;
};

static constexpr int shadow = 10;

Apps::Apps(QWidget *window, QPushButton *button) : QWidget(window), button(button)
{
    setObjectName("apps");
    hide();
    auto all = new QVBoxLayout(this);
    all->setContentsMargins(shadow + 10, shadow + 10, shadow + 10, shadow + 8);
    all->setSpacing(0);
    field = new QLineEdit;
    field->setPlaceholderText("Search");
    field->setFixedHeight(32);
    field->setClearButtonEnabled(false);
    QPixmap glass(32, 32);
    glass.setDevicePixelRatio(2);
    glass.fill(Qt::transparent);
    QPainter p(&glass);
    p.setRenderHint(QPainter::Antialiasing);
    p.setPen(QPen(QColor("#8a949c"), 1.5, Qt::SolidLine, Qt::RoundCap));
    p.drawEllipse(QPointF(7, 7), 4.5, 4.5);
    p.drawLine(QPointF(10.5, 10.5), QPointF(14, 14));
    p.end();
    field->addAction(QIcon(glass), QLineEdit::LeadingPosition);
    view = new QListWidget;
    view->setItemDelegate(new AppRows(this));
    view->setFocusPolicy(Qt::NoFocus);
    view->setFrameShape(QFrame::NoFrame);
    view->setSelectionMode(QAbstractItemView::NoSelection);
    view->setVerticalScrollMode(QAbstractItemView::ScrollPerPixel);
    view->setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    view->setAccessibleName("Open apps");
    none = new QLabel(view);
    none->setAlignment(Qt::AlignCenter);
    none->setForegroundRole(QPalette::PlaceholderText);
    auto foot = new QHBoxLayout;
    foot->setContentsMargins(0, 9, 0, 0);
    foot->setSpacing(5);
    other = new QPushButton;
    other->setFocusPolicy(Qt::NoFocus);
    other->setCheckable(false);
    foot->addWidget(other);
    foot->addStretch();
    verb = new QLabel;
    verb->setForegroundRole(QPalette::PlaceholderText);
    verb->setContentsMargins(1, 0, 5, 0);
    for (const char *key : {"↑", "↓", "↵", "", "Esc"}) {
        auto cap = *key ? new QLabel(QString::fromUtf8(key)) : verb;
        if (*key) {
            cap->setObjectName("cap");
            cap->setAlignment(Qt::AlignCenter);
            cap->setFixedHeight(18);
            cap->setMinimumWidth(19);
        }
        foot->addWidget(cap);
    }
    all->addWidget(field);
    all->addSpacing(4);
    all->addWidget(view);
    all->addSpacing(4);
    all->addLayout(foot);
    setStyleSheet("#apps QLabel{font-size:12px} #apps QLineEdit{font-size:13px} #cap{font-size:11px;font-weight:500;background:palette(midlight);"
                  "color:palette(window-text);border-radius:4px;padding:0 5px}"
                  "#apps QPushButton{border:1px solid transparent;border-radius:4px;background:transparent;color:palette(link);font-size:13px;"
                  "font-weight:600;padding:2px 6px}"
                  "#apps QListWidget{background:palette(window)}");
    connect(field, &QLineEdit::textChanged, this, [this](const QString &text) { if (open()) change([&] { list.search(text); }); });
    connect(other, &QPushButton::clicked, this, &Apps::turn);
    for (QObject *o : QList<QObject *>{field, view->viewport(), other, button}) o->installEventFilter(this);
}

void Apps::offer(int what)
{
    offered = what;
    button->setEnabled(what & 1);
    if (!what) dismiss();
}

void Apps::toggle()
{
    if (open()) return dismiss();
    button->setChecked(false);
    if (!(offered & 1)) return;
    list = {};
    list.starts = offered & 2;
    button->setChecked(true);
    show();
    raise();
    change([] {});
    field->setFocus();
    send(5, 0);
}

void Apps::dismiss(bool byMouse)
{
    if (byMouse && open()) calm = QDeadlineTimer(QApplication::doubleClickInterval());
    if (!open()) return;
    hide();
    button->setChecked(false);
    list = {};
    field->setText({}); // Unlike clear() it leaves nothing for Ctrl+Z.
    view->clear();
    icons.clear();
    coming.clear();
    send(0, 0);
    if (closed) closed();
}

// Every step of the user and all news from the computer go through here. New rows show the chosen one, and so do keys.
void Apps::change(const std::function<void()> &step, bool follow)
{
    const auto before = list.rows;
    const auto query = list.query;
    step();
    const auto &rows = list.rows;
    const bool fresh = query != list.query || !std::ranges::equal(before, rows, {}, &AppList::Row::key, &AppList::Row::key) || view->count() != rows.size();
    if (fresh) {
        view->clear();
        view->addItems(QStringList(rows.size()));
    }
    for (int i = 0; i < rows.size(); ++i) {
        QStringList words{rows[i].title, rows[i].below, rows[i].beside, rows[i].alert ? "Wants attention" : ""};
        words.removeAll("");
        auto item = view->item(i);
        item->setData(Qt::AccessibleTextRole, words.join(", "));
        item->setToolTip(rows[i].key < 0 ? QString() : "<qt>" + rows[i].title.toHtmlEscaped() + "</qt>"); // Shown as it is, also with tags in it.
        item->setFlags(rows[i].key < 0 ? Qt::NoItemFlags : Qt::ItemIsEnabled | Qt::ItemIsSelectable);
    }
    const bool onButton = list.chosen == rows.size();
    other->setText(list.starting ? "‹ Open Apps" : "＋ Start an App");
    other->setVisible(list.turns());
    verb->setText(onButton ? "Open" : list.starting ? "Start" : "Bring here");
    none->setText(list.nothing());
    none->setVisible(!none->text().isEmpty());
    if (none->isVisible()) tall = 72;
    else if (!rows.isEmpty()) { tall = 0; for (const auto &row : rows) tall += high(row); }
    place();
    view->viewport()->update();
    if (!(follow || fresh) || list.chosen < 0) return;
    view->setCurrentRow(onButton ? -1 : list.chosen);
    for (int i : {list.chosen - 1, list.chosen}) // With its heading, or one more on the way up.
        if (auto item = view->item(i)) view->scrollToItem(item);
#if QT_VERSION >= QT_VERSION_CHECK(6, 8, 0)
    QAccessibleAnnouncementEvent news(field, onButton ? (none->text() + " " + other->text()).trimmed() : view->item(list.chosen)->data(Qt::AccessibleTextRole).toString());
    QAccessible::updateAccessibility(&news);
#endif
}

void Apps::place()
{
    const auto window = parentWidget()->size();
    const int top = button->mapTo(parentWidget(), QPoint()).y() + button->height() + 6;
    const int around = 2 * shadow + 18 + 32 + 8 + 9 + qMax(20, other->sizeHint().height());
    view->setFixedHeight(qMax(60, qMin(qMin(560, tall), window.height() - top - around + shadow + 2)));
    none->setGeometry(0, 0, 328, view->height());
    const int wide = qMin(348, window.width() - 8) + 2 * shadow;
    setFixedWidth(wide);
    adjustSize();
    const int right = button->mapTo(parentWidget(), QPoint(button->width(), 0)).x();
    QWidget::move(qBound(4, right - wide + 2 * shadow, window.width() - wide + 2 * shadow - 4) - shadow, top - shadow);
    layout()->activate();
    delete std::exchange(ring, nullptr);
    if (list.chosen == list.rows.size()) ring = ringAround(other);
}

void Apps::pick(bool byMouse)
{
    if (byMouse) calm = QDeadlineTimer(QApplication::doubleClickInterval()); // The answer can be faster than the next click.
    if (list.chosen == list.rows.size()) return turn();
    std::optional<std::pair<int, int>> request;
    change([&] { request = list.pick(); });
    if (request) send(request->first, request->second);
}

void Apps::turn()
{
    if (!list.turns()) return;
    change([this] { list.turn(); }, true);
    if (field->text() != list.query) {
        const QSignalBlocker quiet(field);
        field->setText(list.query);
    }
    if (list.starting) send(4, 0);
}

void Apps::receive(int kind, const QByteArray &data)
{
    if (!open()) return;
    if (kind == 0) {
        dismiss();
        return say("Open Apps isn’t available right now");
    }
    if (kind == 1 || kind == 2) return change([&] { list.read(kind, data); });
    const auto id = [&](int at) { return uchar(data[at]) << 8 | uchar(data[at + 1]); };
    if (kind == 3 && coming.erase(id(0))) { // Only icons that were asked for.
        if (icons.size() == 700) icons.clear(); // More than a computer shows at once.
        QPixmap image;
        image.loadFromData(data.mid(2), "PNG");
        icons[id(0)] = image;
        view->viewport()->update();
    } else if (kind == 4) {
        std::pair<bool, QString> result;
        change([&] { result = list.answer(uchar(data[0]), id(1), uchar(data[3])); });
        if (!result.first) return;
        dismiss();
        if (!result.second.isEmpty()) say(result.second);
    }
}

// Asks for it when a row with it comes on screen.
QPixmap Apps::icon(int program, const QString &name)
{
    const bool has = icons.contains(program);
    if (offered & 4 && !has) {
        if (coming.insert(program).second) send(3, program);
        return {};
    }
    if (has && !icons[program].isNull()) return icons[program];
    QPixmap letter(84, 84);
    letter.setDevicePixelRatio(3);
    letter.fill(Qt::transparent);
    QPainter p(&letter);
    p.setRenderHint(QPainter::Antialiasing);
    p.setPen(Qt::NoPen);
    p.setBrush(QColor("#7d8a94"));
    p.drawRoundedRect(QRectF(1, 1, 26, 26), 6, 6);
    p.setPen(Qt::white);
    auto f = font();
    f.setPixelSize(15);
    f.setWeight(QFont::DemiBold);
    p.setFont(f);
    p.drawText(QRectF(0, 0, 28, 28), Qt::AlignCenter, name.left(1).toUpper());
    p.end();
    return icons[program] = letter;
}

bool Apps::eventFilter(QObject *sender, QEvent *event)
{
    // The second click of a double one is no step of its own. Otherwise it would undo the first or go on to the next page.
    if (event->type() == QEvent::MouseButtonDblClick && sender != field) return true;
    if (sender == view->viewport() && (event->type() == QEvent::MouseButtonPress || event->type() == QEvent::MouseButtonRelease)) {
        const auto mouse = static_cast<QMouseEvent *>(event);
        const int row = view->indexAt(mouse->position().toPoint()).row();
        if (mouse->button() != Qt::LeftButton) return true;
        if (event->type() == QEvent::MouseButtonPress) {
            pressed = row;
            change([&] { list.choose(row); });
        } else if (std::exchange(pressed, -1) == row && row >= 0 && row == list.chosen) pick(true);
        return true;
    }
    if (sender != field || event->type() != QEvent::KeyPress) return false;
    const auto key = static_cast<QKeyEvent *>(event);
    if (key->modifiers() & (Qt::ControlModifier | Qt::AltModifier | Qt::MetaModifier)) return false;
    switch (key->key()) {
    case Qt::Key_Up: change([this] { list.move(-1); }, true); return true;
    case Qt::Key_Down: change([this] { list.move(1); }, true); return true;
    case Qt::Key_Return: case Qt::Key_Enter: if (!key->isAutoRepeat()) pick(); return true;
    case Qt::Key_Escape: dismiss(); return true;
    case Qt::Key_Tab: case Qt::Key_Backtab: return true;
    default: return false;
    }
}

void Apps::paintEvent(QPaintEvent *)
{
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    const QRectF box = QRectF(rect()).adjusted(shadow, shadow, -shadow, -shadow);
    p.setPen(Qt::NoPen);
    p.setBrush(QColor(0, 0, 0, 10));
    for (int i = shadow; i > 0; i -= 2) p.drawRoundedRect(box.adjusted(-i, 2 - i, i, i), 10 + i, 10 + i);
    p.setPen(palette().color(QPalette::Mid));
    p.setBrush(palette().color(QPalette::Window));
    p.drawRoundedRect(box.adjusted(.5, .5, -.5, -.5), 10, 10);
    const double line = view->geometry().bottom() + 5.5;
    if (palette().window().color().lightness() < 128) p.setPen(palette().color(QPalette::Midlight)); // The other one is too dark there.
    p.drawLine(QPointF(box.x() + 1, line), QPointF(box.right() - 1, line));
}
