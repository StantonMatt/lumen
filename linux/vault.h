#pragma once

#include <QByteArray>
#include <QList>
#include <QString>

struct Pairing {
    QString token;
    QByteArray credentials;
    int face = -1; // Not saved. It follows from the credentials.
};

class Vault {
public:
    Vault() = default;
    ~Vault();
    Vault(const Vault &) = delete;
    Vault &operator=(const Vault &) = delete;

    bool load(QList<Pairing> &out);
    bool stage(const QString &id, const Pairing &pairing);
    bool commit(const QString &id, const Pairing &pairing);
    bool forget(const QString &id);

private:
    void close();
    int handle = -1;
};
