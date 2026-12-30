#include "stream.h"
#include <QApplication>
#include <QSurfaceFormat>

int main(int argc, char **argv)
{
    QSurfaceFormat format;
    // Qt defaults to OpenGL ES on NVIDIA EGL. The backing store shares desktop GL with Screen.
    format.setRenderableType(QSurfaceFormat::OpenGL);
    format.setVersion(3, 3);
    format.setProfile(QSurfaceFormat::CoreProfile);
    QSurfaceFormat::setDefaultFormat(format);
    QApplication app(argc, argv);
    app.setApplicationName("Lumen");
    app.setOrganizationDomain("lumen.org");
    app.setOrganizationName("Lumen");
    app.setDesktopFileName("org.lumen.client");
    Home::replaceWaiting();
    Home home;
    Stream stream(home);
    home.listen([&] { return !stream.isVisible(); }, [&] { app.quit(); });
    home.open();
    return app.exec();
}
