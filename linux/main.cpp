#include "stream.h"
#include <QApplication>
#include <QSurfaceFormat>

int main(int argc, char **argv)
{
    if (argc == 2 && !qstrcmp(argv[1], "--version")) { puts("Lumen " LUMEN_VERSION); return 0; }
    QSurfaceFormat format;
    // Qt defaults to OpenGL ES on NVIDIA EGL. The backing store shares desktop GL with Screen.
    format.setRenderableType(QSurfaceFormat::OpenGL);
    format.setVersion(3, 3);
    format.setProfile(QSurfaceFormat::CoreProfile);
    QSurfaceFormat::setDefaultFormat(format);
    QApplication app(argc, argv); // Takes Qt's own options out.
    if (argc > 1) { fprintf(stderr, "Lumen doesn't know \"%s\", only --version\n", argv[1]); return 2; }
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
