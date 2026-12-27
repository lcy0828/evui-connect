#pragma once
// Minimal, ABI-exact Qt 4.8.7 (`libQtCore.so.4.8.7`) and Tesla `QtCar` (`2026.26.300.12`) declarations
// verified directly against the target vehicle's ELF `.dynsym` symbol tables.

#include <cstddef>
#include <cstdint>

extern "C" void _Z5qFreePv(void* ptr);

class QEvent;
class QTimerEvent;
class QChildEvent;
class QObjectData;
class QMetaMethod;

namespace Qt {
enum ConnectionType {
    AutoConnection = 0,
    DirectConnection = 1,
    QueuedConnection = 2,
    AutoCompatConnection = 3,
    BlockingQueuedConnection = 4,
    UniqueConnection = 0x80
};
} // namespace Qt

// Qt 4.8.7 x86_64 QByteArray (single `Data*` pointer, atomic refcount at offset 0, char* data at offset 16)
class QByteArray {
public:
    struct Data {
        volatile int ref;
        int alloc;
        int size;
        char* data;
        char array[1];
    };

    QByteArray() noexcept : d(&shared_null) { __sync_fetch_and_add(&d->ref, 1); }
    QByteArray(const QByteArray&) = delete;
    QByteArray& operator=(const QByteArray&) = delete;

    ~QByteArray() {
        if (d && __sync_sub_and_fetch(&d->ref, 1) == 0) {
            _Z5qFreePv(d);
        }
    }

    const char* constData() const noexcept { return d ? d->data : ""; }
    int size() const noexcept { return d ? d->size : 0; }

private:
    static Data shared_null;
    Data* d;
};

// Qt 4.8.7 x86_64 QString (single `Data*` pointer, exported `fromUtf8`, `toUtf8`, `free`)
class QString {
public:
    struct Data {
        volatile int ref;
        int alloc;
        int size;
        uint16_t* data;
        uint16_t clean : 1;
        uint16_t simpletext : 1;
        uint16_t righttoleft : 1;
        uint16_t asciiCache : 1;
        uint16_t capacity : 1;
        uint16_t reserved : 11;
        uint16_t array[1];
    };

    static QString fromUtf8(const char* str, int size = -1);
    QByteArray toUtf8() const;

    QString(const QString& other) noexcept : d(other.d) {
        if (d) __sync_fetch_and_add(&d->ref, 1);
    }
    QString& operator=(const QString&) = delete;

    ~QString() {
        if (d && __sync_sub_and_fetch(&d->ref, 1) == 0) {
            free(d);
        }
    }

private:
    static void free(Data* d);
    Data* d;
};

// Qt 4.8.7 QRect (`x1, y1, x2, y2` inclusive coordinates, passed in two 64-bit registers on x86_64 SysV ABI)
class QRect {
public:
    constexpr QRect() noexcept : x1(0), y1(0), x2(-1), y2(-1) {}
    constexpr QRect(int left, int top, int width, int height) noexcept
        : x1(left), y1(top), x2(left + width - 1), y2(top + height - 1) {}

    int x1;
    int y1;
    int x2;
    int y2;
};
static_assert(sizeof(QRect) == 16, "Qt4 QRect must be 16 bytes");

// Qt 4.8.7 QMetaObject (`sizeof == 32` verified in libQtCore.so.4.8.7 & libQtCarGUI.so.1.0.0)
struct QMetaObject {
    enum Call {
        InvokeMetaMethod = 0,
        ReadProperty = 1,
        WriteProperty = 2,
        ResetProperty = 3,
        QueryPropertyDesignable = 4,
        QueryPropertyScriptable = 5,
        QueryPropertyStored = 6,
        QueryPropertyEditable = 7,
        QueryPropertyUser = 8,
        CreateInstance = 9
    };

    int indexOfSignal(const char* signal) const;

    struct {
        const QMetaObject* superdata;
        const char* stringdata;
        const unsigned int* data;
        const void* extradata;
    } d;
};
static_assert(sizeof(QMetaObject) == 32, "Qt4 QMetaObject must be 32 bytes");

// Qt 4.8.7 QObject (`_ZTV7QObject` size == 112 bytes == 14 pointers: offset, rtti, + 12 virtuals)
class QObject {
public:
    explicit QObject(QObject* parent = nullptr);
    virtual const QMetaObject* metaObject() const;
    virtual void* qt_metacast(const char* clname);
    virtual int qt_metacall(QMetaObject::Call call, int id, void** argv);
    virtual ~QObject();

    virtual bool event(QEvent* e);
    virtual bool eventFilter(QObject* watched, QEvent* e);

    int startTimer(int interval);
    void killTimer(int id);

    static bool connect(const QObject* sender,
                        const char* signal,
                        const QObject* receiver,
                        const char* member,
                        Qt::ConnectionType type = Qt::AutoConnection);
    static bool disconnect(const QObject* sender,
                           const char* signal,
                           const QObject* receiver,
                           const char* member);

    static const QMetaObject staticMetaObject;

protected:
    virtual void timerEvent(QTimerEvent* e);
    virtual void childEvent(QChildEvent* e);
    virtual void customEvent(QEvent* e);
    virtual void connectNotify(const char* signal);
    virtual void disconnectNotify(const char* signal);

    QObjectData* d_ptr;
};
static_assert(sizeof(QObject) == 16, "Qt4 x86_64 QObject must be 16 bytes");

// Tesla QtCar (`libQtCarUIFramework.so.1.0.0` & `libQtCarGUI.so.1.0.0`) exported interfaces
class DataValue : public QObject {
public:
    bool isValid() const;
    QString toString() const;
};

class DisplayView : public QObject {
public:
    void setViewName(const QString& name);
    QString viewName() const;
    void setFrame(QRect rect);
    void show(bool visible);
    bool isVisible(DisplayView* ancestor = nullptr);
    void lower(DisplayView* belowPeer);
    void raise(DisplayView* abovePeer);
    void changeParent(DisplayView* newParent);
    void resignTouchFocus();
    void touchCanceled(int touchId);
    DisplayView* parentView();
    DisplayView* getSubViewByUIMarkupName(const QString& name, bool recursive);
};

// Constructed via `::operator new(EVUI_QTCAR_VIEW_SIZE)` (`0x968`) without subclassing,
// preserving 100% of Tesla's native 70-entry DisplayView/ExternalInteractiveView vtable.
class ExternalInteractiveView : public DisplayView {
public:
    ExternalInteractiveView(DisplayView* parent, const QString& windowTitle, bool interactive);
};

class VehicleUtils {
public:
    static bool isGearValid();
    static bool isGearReverse();
    static bool inDrivingGear(bool includeReverse);
};

class SteeringWheelControlsManager : public QObject {
public:
    static SteeringWheelControlsManager* instance();
};

class CenterDisplay : public DisplayView {};

class AppManager : public QObject {
public:
    void discoverApps(const QString& appsDir, bool reload);
};

extern CenterDisplay* theCenterDisplay;
extern AppManager* theAppManager;
