#include "stream.h"
#include <QApplication>
#include <QSurfaceFormat>

int main(int argc, char **argv)
{
    QSurfaceFormat format;
    format.setVersion(3, 3);
    format.setProfile(QSurfaceFormat::CoreProfile);
    QSurfaceFormat::setDefaultFormat(format);
    QApplication app(argc, argv);
    app.setApplicationName("Lumen");
    app.setOrganizationDomain("lumen.org");
    app.setOrganizationName("Lumen");
    app.setDesktopFileName("org.lumen.client");
    Home home;
    Stream stream(home);
    home.open();
    return app.exec();
}
