#include "screen.h"
#include "decoder.h"

#include <QOpenGLShaderProgram>
#include <QPaintEvent>
#include <utility>

static constexpr auto vertex = R"(#version 330 core
out vec2 uv;
void main() {
    vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    uv = vec2(p.x, 1.0 - p.y);
    gl_Position = vec4(2.0 * p - 1.0, 0.0, 1.0);
}
)";

static constexpr auto fragment = R"(#version 330 core
uniform bool dimmed;
uniform sampler2D luma;
uniform sampler2D chroma;
in vec2 uv;
out vec4 color;
void main() {
    // Pixelforge samples chroma on the left column, midway between rows.
    vec2 pos = uv * vec2(textureSize(luma, 0)) + vec2(0.5, 0.0);
    vec2 c = texture(chroma, pos / (2.0 * vec2(textureSize(chroma, 0)))).rg;
    // Invert the limited-range BT.709 matrix on the original sRGB values.
    float y = (texture(luma, uv).r * 255.0 - 16.0) / 219.0;
    vec2 cbcr = (c * 255.0 - 128.0) / 224.0;
    if (dimmed) cbcr = vec2(0.0);
    color = vec4(y + 1.5748 * cbcr.y,
                 y - 0.187324 * cbcr.x - 0.468124 * cbcr.y,
                 y + 1.8556 * cbcr.x, 1.0);
}
)";

Screen::Screen(QWidget *parent) : QOpenGLWidget(parent)
{
    requested = format();
    requested.setRenderableType(QSurfaceFormat::OpenGL);
    requested.setVersion(3, 3);
    requested.setProfile(QSurfaceFormat::CoreProfile);
    setFormat(requested);
}

Screen::~Screen()
{
    cleanup();
}

// `beside` changes together with this picture. If both were to be redrawn, Qt would fill and upload the whole window anew,
// about 5 ms on a large one. So the picture is drawn here, and the window takes it along when it redraws the other.
void Screen::present(std::shared_ptr<AVFrame> next, QWidget *beside)
{
    frame = std::move(next);
    fresh = true;
    if (!beside || !beside->isVisible() || !isValid()) return update();
    QPaintEvent event(rect());
    makeCurrent();
    paintEvent(&event);
    doneCurrent();
    beside->update();
}

void Screen::dim(bool value)
{
    if (dimmed == value) return;
    dimmed = value;
    update();
}

void Screen::clear()
{
    present(nullptr);
}

// In the screen's own pixels. A picture made for this place is off by at most what whole and even numbers cost.
// Scaling it for that would blur every line, so it keeps its size and may lose a row at the edge.
QRect Screen::fit(QSize area, QSize picture)
{
    const auto spare = area - picture;
    const bool made = spare.width() >= -2 && spare.height() >= -2 && qMin(spare.width(), spare.height()) <= 2;
    const auto size = made ? picture : picture.scaled(area, Qt::KeepAspectRatio);
    return {(area.width() - size.width()) / 2, (area.height() - size.height()) / 2, size.width(), size.height()};
}

QRect Screen::pixels() const
{
    return fit(area(), {frame->width, frame->height});
}

QRect Screen::videoRect() const
{
    if (!frame)
        return {};
    const auto r = pixels();
    const auto scale = devicePixelRatioF();
    return QRectF(QPointF(r.topLeft()) / scale, QSizeF(r.size()) / scale).toRect();
}

void Screen::cleanup()
{
    if (!program)
        return;
    disconnect(context(), &QOpenGLContext::aboutToBeDestroyed, this, &Screen::cleanup);
    makeCurrent();
    program.reset();
    if (vao) {
        glDeleteTextures(2, textures);
        glDeleteVertexArrays(1, &vao);
        vao = 0;
    }
    doneCurrent();
    allocated = {};
}

void Screen::initializeGL()
{
    initializeOpenGLFunctions();
    connect(context(), &QOpenGLContext::aboutToBeDestroyed, this, &Screen::cleanup);
    glClearColor(0, 0, 0, 1);
    program = std::make_unique<QOpenGLShaderProgram>();
    if (!program->addShaderFromSourceCode(QOpenGLShader::Vertex, vertex)
        || !program->addShaderFromSourceCode(QOpenGLShader::Fragment, fragment)
        || !program->link() || !program->bind())
        return;
    program->setUniformValue("chroma", 1);
    program->release();

    glGenVertexArrays(1, &vao);
    glGenTextures(2, textures);
    for (auto texture : textures) {
        glBindTexture(GL_TEXTURE_2D, texture);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    }
}

void Screen::paintEvent(QPaintEvent *event)
{
    QOpenGLWidget::paintEvent(event);
    // Qt never enters paintGL if creating the context failed.
    if (frame && (!isValid() || allocated.isEmpty()) && failed) {
        if (!std::exchange(reported, true)) {
            auto log = qWarning();
            auto describe = [&](const QSurfaceFormat &f) {
                log << f.renderableType() << f.version() << f.profile();
            };
            log << "Lumen video display unavailable, requested";
            describe(requested);
            log << "received";
            if (isValid()) describe(context()->format());
            else log << "no context";
        }
        failed();
    }
}

void Screen::paintGL()
{
    glClear(GL_COLOR_BUFFER_BIT);
    if (!frame || !vao)
        return;

    const QSize source(frame->width, frame->height);
    for (int i = 0; i < 2; ++i) {
        glActiveTexture(GL_TEXTURE0 + i);
        glBindTexture(GL_TEXTURE_2D, textures[i]);
        if (!fresh && source == allocated)
            continue;
        const int w = i ? (frame->width + 1) / 2 : frame->width;
        const int h = i ? (frame->height + 1) / 2 : frame->height;
        const GLenum format = i ? GL_RG : GL_RED;
        if (source != allocated)
            glTexImage2D(GL_TEXTURE_2D, 0, i ? GL_RG8 : GL_R8, w, h, 0, format, GL_UNSIGNED_BYTE, nullptr);
        const auto stride = frame->linesize[i];
        glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
        const int bytesPerTexel = i ? 2 : 1;
        if (stride > 0 && stride % bytesPerTexel == 0) {
            glPixelStorei(GL_UNPACK_ROW_LENGTH, stride / bytesPerTexel);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w, h, format, GL_UNSIGNED_BYTE, frame->data[i]);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
        } else {
            for (int row = 0; row < h; ++row)
                glTexSubImage2D(GL_TEXTURE_2D, 0, 0, row, w, 1, format, GL_UNSIGNED_BYTE,
                                frame->data[i] + row * stride);
        }
    }
    glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    glActiveTexture(GL_TEXTURE0);

    // A failed upload can leave the preceding desktop in either texture.
    if (glGetError() != GL_NO_ERROR) {
        allocated = {};
        return;
    }
    const auto viewport = pixels();
    glViewport(viewport.x(), qRound(height() * devicePixelRatioF()) - viewport.y() - viewport.height(),
               viewport.width(), viewport.height());
    program->bind();
    program->setUniformValue("dimmed", GLint(dimmed));
    glBindVertexArray(vao);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    glBindVertexArray(0);
    program->release();
    allocated = glGetError() == GL_NO_ERROR ? source : QSize();
    if (std::exchange(fresh, false) && !allocated.isEmpty() && painted)
        painted();
}
