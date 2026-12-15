# Интерфейс источника: свой приёмник подключается без правок сервера

Зачем: если завтра мы сделаем свой SDR или захотим подключить чужой самодельный,
он должен встать в Призму как ещё один драйвер, а не как отдельная сборка.

Два пути подключения, оба поддерживаются.

## Путь 1. Сетевой источник (проще всего)

Приёмник отдаёт IQ по TCP в формате `rtl_tcp`. Сервер подключается по адресу и
порту. Подходит для всего, что умеет отдавать отсчёты по сети: самодельный SDR
на ПЛИС, малинка с АЦП, удалённый приёмник в другой комнате.

Формат: заголовок `RTL0`, затем комплексные отсчёты `uint8` (I, Q) или `float32`
в расширенном режиме. Точная раскладка будет описана в `docs/PROTOCOL-TCP.md`
вместе с реализацией.

## Путь 2. Плагин (динамическая библиотека)

Библиотека `.so` (`.dll` на Windows) с C-интерфейсом без зависимостей от Rust.
Кладётся в каталог `sources/`, подхватывается при старте сервера и появляется в
списке источников.

### Обязательные функции

```c
// Открыть приёмник. args — строка из конфигурации, может быть пустой.
// При ошибке вернуть NULL и заполнить err.
void* prism_open(const char* args, char* err, size_t errlen);

// Начать приём. center_hz — центральная частота, rate — частота дискретизации,
// gain_db — усиление (если приёмник его не умеет, значение игнорируется).
// Вернуть 0 при успехе, отрицательное число при ошибке.
int prism_start(void* src, double center_hz, double rate, double gain_db);

// Прочитать до max_pairs пар I/Q в буфер как чередующиеся float32: I0 Q0 I1 Q1 ...
// timeout_ms — сколько ждать данных, прежде чем вернуть 0.
// Вернуть число прочитанных пар, 0 по таймауту, отрицательное при ошибке.
int prism_read(void* src, float* iq, size_t max_pairs, int timeout_ms);

// Остановить приём.
int prism_stop(void* src);

// Закрыть и освободить.
void prism_close(void* src);
```

### Необязательные функции

```c
// Описание возможностей: диапазон, максимальная частота дискретизации,
// есть ли управление усилением, сколько каналов.
const prism_caps* prism_caps_get(void* src);

// Перестроить частоту на ходу.
int prism_set_freq(void* src, double hz);
// Сменить усиление на ходу.
int prism_set_gain(void* src, double db);
// Текст последней ошибки.
const char* prism_error(void* src);
// Версия интерфейса плагина.
int prism_abi_version(void);
```

### Правила

1. **Формат отсчётов один:** `float32`, чередование I и Q, диапазон −1…+1.
   Всё преобразование к этому виду — забота плагина.
2. **Потокобезопасность:** `prism_read` вызывается из одного потока, `prism_stop`
   и `prism_close` — из другого. Плагин обязан это пережить.
3. **Без блокировок навсегда:** `prism_read` уважает `timeout_ms`.
4. **Никаких зависимостей:** плагин линкуется только с системной библиотекой
   C. Всё, что нужно драйверу, он загружает сам.
5. **Версия интерфейса:** сервер проверяет `prism_abi_version` и не грузит
   плагин, если версия не совпадает.

### Пример скелета

```c
#include <stdlib.h>
#include <string.h>

typedef struct { int running; } my_src;

void* prism_open(const char* args, char* err, size_t errlen) {
    (void)args; (void)err; (void)errlen;
    my_src* s = calloc(1, sizeof(my_src));
    return s;
}

int prism_start(void* p, double center, double rate, double gain) {
    (void)center; (void)rate; (void)gain;
    ((my_src*)p)->running = 1;
    return 0;
}

int prism_read(void* p, float* iq, size_t max_pairs, int timeout_ms) {
    my_src* s = p;
    if (!s->running) return -1;
    // здесь читаем из своего SDR и раскладываем в iq как I,Q
    (void)max_pairs; (void)timeout_ms; (void)iq;
    return 0;
}

int prism_stop(void* p) { ((my_src*)p)->running = 0; return 0; }
void prism_close(void* p) { free(p); }
int prism_abi_version(void) { return 1; }
```

## Что это даёт

- Свой SDR в будущем — это плагин на пару сотен строк, без переделки сервера.
- Чужой самодельный приёмник подключается так же.
- Основные свистки идут через SoapySDR, а плагин остаётся путём для тех, кого
  в SoapySDR нет или кто тормозит.
