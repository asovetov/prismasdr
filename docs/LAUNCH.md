# Тексты для выкладки

Черновики для GitHub и анонсов. Публиковать только после согласования.

## Описание репозитория (поле About, до 350 знаков)

Веб-приёмник для RTL-SDR: спектр, водопад, звук и декодеры в браузере.
Сервер на Rust, интерфейс без сборки и без внешних библиотек. Свой код для
APRS, POCSAG и ADS-B.

## Темы (topics, до 20)

```
sdr
rtl-sdr
software-defined-radio
websdr
rust
axum
ads-b
aprs
pocsag
websocket
hamradio
radio
dsp
```

## Анонс, русский (Habr, Telegram, профильные чаты)

**Призма SDR: свой веб-приёмник вместо готовых**

Собрал веб-SDR для RTL-SDR. Сервер на Rust, интерфейс на чистом JavaScript и
Canvas, без сборки и без CDN.

Что внутри:

- приём с свистка, спектр 2048 бинов, водопад 18 кадров в секунду;
- звук: АМ, узкая и широкая ЧМ, две боковые, телеграф;
- полоса пропускания с отдельными нижней и верхней границами и тремя ступенями
  крутизны спада;
- зум сужает полосу захвата через дискретизацию свистка, а не растягивает
  картинку: на 250 кГц получается 122 Гц на бин;
- APRS, POCSAG и ADS-B разбираются своим кодом, FT8 и WSPR подключаются внешней
  программой;
- шесть тем оформления, всё настраивается из веба.

Чего нет, чтобы не искали: поддержки других приёмников кроме RTL-SDR, своих
декодеров FT8, учётных записей. APRS, POCSAG и ADS-B проверены на
синтезированных сигналах: живых пакетов и бортов пока не поймал, нужна антенна.

Лицензия AGPL-3.0: список меток станций взят из OpenWebRX+.

## Announcement, English (Show HN, r/RTLSDR)

**Prisma SDR: a browser SDR server for RTL-SDR, written in Rust**

I wanted a web receiver that I could tune from my phone without fighting menus,
so I wrote one.

What works: 2048-bin spectrum and waterfall, AM/NFM/WFM/USB/LSB/CW audio with
separate low and high cut and three filter slopes, and zoom that actually narrows
the captured bandwidth by lowering the sample rate (2.4 to 0.25 MSps, 122 Hz per
bin at the bottom) instead of stretching pixels.

Decoders: APRS, POCSAG and ADS-B are my own code. FT8/WSPR are handled by calling
an external program, because LDPC and fine sync are not worth rewriting.

Not done yet: only RTL-SDR is supported, there is no user authentication, and the
decoders are verified on synthesized signals because my antenna does not hear
anything on 144.8 MHz or 1090 MHz right now.

Server: Rust with axum. Frontend: plain JS and Canvas, no build step, no CDN.
License AGPL-3.0 because the station label list comes from OpenWebRX+.

## Коммит-сообщение для первого пуша

```
Начальная версия: приём, водопад, звук, декодеры, админка, темы
```
