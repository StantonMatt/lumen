#pragma once

#include <QOpenGLExtraFunctions>
#include <QOpenGLWidget>
#include <functional>
#include <memory>

struct AVFrame;
class QOpenGLShaderProgram;

class Screen : public QOpenGLWidget, private QOpenGLExtraFunctions {
public:
    explicit Screen(QWidget *parent = nullptr);
    ~Screen() override;
    void present(std::shared_ptr<AVFrame> frame, QWidget *beside = nullptr);
    void clear();
    void colour(double value); // 0 is grey.
    QRect videoRect() const;
    QSize area() const { return (QSizeF(size()) * devicePixelRatioF()).toSize(); } // In the screen's own pixels.
    static QRect fit(QSize area, QSize picture);

    std::function<void()> failed;
    std::function<void()> painted;

private:
    void initializeGL() override;
    void paintGL() override;
    void paintEvent(QPaintEvent *event) override;
    void cleanup();
    QRect pixels() const;

    std::shared_ptr<AVFrame> frame;
    QSurfaceFormat requested;
    bool fresh = false, reported = false;
    float chroma = 1;
    std::unique_ptr<QOpenGLShaderProgram> program;
    GLuint vao = 0;
    GLuint textures[2] = {};
    QSize allocated;
};
