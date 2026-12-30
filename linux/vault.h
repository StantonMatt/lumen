#pragma once

#include <QByteArray>
#include <QList>
#include <QString>
#include <functional>

class QObject;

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

    // At once while the wallet is open. Otherwise KDE may ask for a password first, and the answer comes whenever it comes.
    using Loaded = std::function<void(bool, QList<Pairing>)>;
    void load(QObject *owner, Loaded done);
    bool stage(const QString &id, const Pairing &pairing);
    bool commit(const QString &id, const Pairing &pairing);
    bool forget(const QString &id);

private:
    bool read(QList<Pairing> &out);
    void close();
    int handle = -1;
};
