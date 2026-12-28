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
    void present(std::shared_ptr<AVFrame> frame);
    void clear();
    void dim(bool value);
    QRect videoRect() const;

    std::function<void()> failed;
    std::function<void()> painted;

private:
    void initializeGL() override;
    void paintGL() override;
    void paintEvent(QPaintEvent *event) override;
    void cleanup();

    std::shared_ptr<AVFrame> frame;
    QSurfaceFormat requested;
    bool fresh = false, dimmed = false, reported = false;
    std::unique_ptr<QOpenGLShaderProgram> program;
    GLuint vao = 0;
    GLuint textures[2] = {};
    QSize allocated;
};
