package com.localbooru.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.res.ColorStateList;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Bundle;
import android.os.IBinder;
import android.os.PowerManager;
import android.os.SystemClock;
import android.view.View;
import android.widget.RemoteViews;

import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;

public class MediaPlaybackService extends Service {
    public static final String CHANNEL_ID = "localbooru_media_v1";
    public static final int NOTIF_ID = 101;

    public static final String ACTION_UPDATE = "com.localbooru.app.ACTION_UPDATE";
    public static final String ACTION_STOP = "com.localbooru.app.ACTION_STOP";
    public static final String ACTION_THEME = "com.localbooru.app.ACTION_THEME";
    public static final String ACTION_PREV = "com.localbooru.app.ACTION_PREV";
    public static final String ACTION_PLAY_PAUSE = "com.localbooru.app.ACTION_PLAY_PAUSE";
    public static final String ACTION_NEXT = "com.localbooru.app.ACTION_NEXT";
    public static final String ACTION_TOGGLE_FAV = "com.localbooru.app.ACTION_TOGGLE_FAV";

    private MediaSession mediaSession;
    private PowerManager.WakeLock wakeLock;
    private WifiManager.WifiLock wifiLock;
    private AudioManager audioManager;
    private AudioFocusRequest focusRequest;
    private boolean noisyRegistered = false;

    private String curTitle = "LocalBooru";
    private String curArtist = "";
    private String curAlbum = "";
    private String curCoverUrl = "";
    private Bitmap curCoverBmp = null;
    private Bitmap cachedAppIcon = null;
    // Цвета уведомления от веб-темы (статика: переживают рестарт сервиса в процессе).
    private static int notifAccent = 0xFF89B4FA;
    private static int notifText = 0xFFCDD6F4;
    private static int notifSub = 0xFFA6ADC8;
    private static int notifGlyph = 0xFFFFFFFF;
    private static Bitmap playBmpCache = null;
    private static long playBmpKey = Long.MIN_VALUE;
    private boolean hasTrack = false;
    private boolean curPlaying = false;
    private boolean curFavorite = false;
    private long curDurationMs = 0;
    private long curPositionMs = 0;

    private final BroadcastReceiver noisyReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            if (AudioManager.ACTION_AUDIO_BECOMING_NOISY.equals(intent.getAction())) {
                MainActivity.dispatchMediaAction("pause", 0);
            }
        }
    };

    private final AudioManager.OnAudioFocusChangeListener focusListener = focusChange -> {
        if (focusChange == AudioManager.AUDIOFOCUS_LOSS
                || focusChange == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
            MainActivity.dispatchMediaAction("pause", 0);
        }
    };

    @Override
    public void onCreate() {
        super.onCreate();
        audioManager = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        createChannel();

        mediaSession = new MediaSession(this, "LocalBooruMediaSession");
        mediaSession.setFlags(
                MediaSession.FLAG_HANDLES_MEDIA_BUTTONS | MediaSession.FLAG_HANDLES_TRANSPORT_CONTROLS
        );
        mediaSession.setCallback(new MediaSession.Callback() {
            @Override
            public void onPlay() {
                MainActivity.dispatchMediaAction("play", 0);
            }

            @Override
            public void onPause() {
                MainActivity.dispatchMediaAction("pause", 0);
            }

            @Override
            public void onSkipToNext() {
                MainActivity.dispatchMediaAction("next", 0);
            }

            @Override
            public void onSkipToPrevious() {
                MainActivity.dispatchMediaAction("prev", 0);
            }

            @Override
            public void onSeekTo(long pos) {
                MainActivity.dispatchMediaAction("seek", pos);
            }

            @Override
            public void onStop() {
                MainActivity.dispatchMediaAction("stop", 0);
                stopEverything();
            }

            @Override
            public void onCustomAction(String action, Bundle extras) {
                if (ACTION_TOGGLE_FAV.equals(action)) {
                    MainActivity.dispatchMediaAction("toggle_fav", 0);
                } else if (ACTION_STOP.equals(action)) {
                    MainActivity.dispatchMediaAction("stop", 0);
                    stopEverything();
                }
            }
        });
        mediaSession.setActive(true);

        PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
        if (pm != null) {
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "LocalBooru::AudioWakeLock");
            wakeLock.setReferenceCounted(false);
        }
        WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
        if (wm != null) {
            int mode = Build.VERSION.SDK_INT >= 29
                    ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                    : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
            wifiLock = wm.createWifiLock(mode, "LocalBooru::AudioWifiLock");
            wifiLock.setReferenceCounted(false);
        }

        try {
            registerReceiver(noisyReceiver, new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY));
            noisyRegistered = true;
        } catch (Exception ignored) {}
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent == null) {
            return START_NOT_STICKY;
        }
        String act = intent.getAction();
        if (ACTION_STOP.equals(act)) {
            stopEverything();
            return START_NOT_STICKY;
        }
        if (ACTION_PREV.equals(act)) {
            MainActivity.dispatchMediaAction("prev", 0);
            return START_STICKY;
        }
        if (ACTION_PLAY_PAUSE.equals(act)) {
            MainActivity.dispatchMediaAction("toggle", 0);
            return START_STICKY;
        }
        if (ACTION_NEXT.equals(act)) {
            MainActivity.dispatchMediaAction("next", 0);
            return START_STICKY;
        }
        if (ACTION_TOGGLE_FAV.equals(act)) {
            MainActivity.dispatchMediaAction("toggle_fav", 0);
            return START_STICKY;
        }

        if (ACTION_THEME.equals(act)) {
            notifAccent = intent.getIntExtra("accent", notifAccent);
            notifText = intent.getIntExtra("text", notifText);
            notifSub = intent.getIntExtra("sub", notifSub);
            notifGlyph = intent.getIntExtra("glyph", notifGlyph);
            playBmpCache = null;
            if (hasTrack) {
                updateSessionAndNotification();
            }
            // Без трека сервис НЕ останавливаем: следом обычно идёт UPDATE с
            // startForegroundService, и stopSelf() здесь ронял процесс
            // (ForegroundServiceDidNotStartInTimeException при старте аудио).
            return START_STICKY;
        }

        if (ACTION_UPDATE.equals(act)) {
            hasTrack = true;
            if (intent.hasExtra("accent")) {
                notifAccent = intent.getIntExtra("accent", notifAccent);
                notifText = intent.getIntExtra("text", notifText);
                notifSub = intent.getIntExtra("sub", notifSub);
                notifGlyph = intent.getIntExtra("glyph", notifGlyph);
                playBmpCache = null;
            }
            curTitle = nonEmpty(intent.getStringExtra("title"), "LocalBooru");
            curArtist = nonNull(intent.getStringExtra("artist"));
            curAlbum = nonNull(intent.getStringExtra("album"));
            curPlaying = intent.getBooleanExtra("playing", false);
            curFavorite = intent.getBooleanExtra("favorite", false);
            curDurationMs = Math.max(0, intent.getLongExtra("durationMs", 0));
            curPositionMs = Math.max(0, intent.getLongExtra("positionMs", 0));
            String newCover = nonNull(intent.getStringExtra("coverUrl"));

            if (curPlaying) {
                acquireLocks();
            } else {
                releaseLocks();
            }

            if (!newCover.equals(curCoverUrl)) {
                curCoverUrl = newCover;
                curCoverBmp = null;
                if (!newCover.isEmpty()) {
                    loadCoverAsync(newCover);
                }
            }

            updateSessionAndNotification();
        }
        return START_STICKY;
    }

    private void stopEverything() {
        hasTrack = false;
        try {
            NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) nm.cancel(NOTIF_ID);
        } catch (Exception ignored) {}
        if (mediaSession != null) mediaSession.setActive(false);
        releaseLocks();
        abandonAudioFocus();
        stopForeground(true);
        stopSelf();
    }

    private Bitmap appIconBmp() {
        if (cachedAppIcon == null) {
            try {
                // PNG напрямую: decodeResource на адаптивной XML-иконке даёт null.
                cachedAppIcon = BitmapFactory.decodeResource(getResources(), R.mipmap.ic_launcher_foreground);
            } catch (Exception ignored) {}
            if (cachedAppIcon == null) {
                try {
                    cachedAppIcon = BitmapFactory.decodeResource(getResources(), R.mipmap.ic_launcher);
                } catch (Exception ignored) {}
            }
        }
        return cachedAppIcon;
    }

    private static float luminance(int color) {
        int r = (color >> 16) & 0xFF;
        int g = (color >> 8) & 0xFF;
        int b = color & 0xFF;
        return (0.299f * r + 0.587f * g + 0.114f * b) / 255f;
    }

    // Тёмные цвета текста светлых тем на тёмной карточке системы нечитаемы — светлый фолбэк.
    private static int adjTextColor(int color, int fallback) {
        return luminance(color) < 0.35f ? fallback : color;
    }

    // Круглая акцентная кнопка play/pause битмапкой: цвет берётся из веб-темы.
    private Bitmap playButtonBmp() {
        long key = ((long) (notifAccent & 0xFFFFFF) << 33)
                | ((long) (notifGlyph & 0xFFFFFF) << 9)
                | (curPlaying ? 1L : 0L);
        if (playBmpCache != null && playBmpKey == key) return playBmpCache;
        int size = 144;
        Bitmap bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(bmp);
        Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        p.setColor(notifAccent);
        canvas.drawCircle(size / 2f, size / 2f, size / 2f, p);
        p.setColor(notifGlyph);
        if (curPlaying) {
            float bw = size * 0.10f;
            float bh = size * 0.34f;
            float gap = size * 0.11f;
            float y = (size - bh) / 2f;
            float x = (size - (2 * bw + gap)) / 2f;
            canvas.drawRect(x, y, x + bw, y + bh, p);
            canvas.drawRect(x + bw + gap, y, x + 2 * bw + gap, y + bh, p);
        } else {
            float w = size * 0.34f;
            float h = size * 0.30f;
            float x = (size - w) / 2f + size * 0.03f;
            Path path = new Path();
            path.moveTo(x, (size - h) / 2f);
            path.lineTo(x + w, size / 2f);
            path.lineTo(x, (size + h) / 2f);
            path.close();
            canvas.drawPath(path, p);
        }
        playBmpCache = bmp;
        playBmpKey = key;
        return bmp;
    }

    private void loadCoverAsync(final String urlStr) {
        new Thread(() -> {
            try {
                HttpURLConnection conn = (HttpURLConnection) new URL(urlStr).openConnection();
                conn.setConnectTimeout(4000);
                conn.setReadTimeout(5000);
                conn.connect();
                if (conn.getResponseCode() == 200) {
                    try (InputStream is = conn.getInputStream()) {
                        Bitmap bmp = BitmapFactory.decodeStream(is);
                        if (bmp != null && urlStr.equals(curCoverUrl)) {
                            curCoverBmp = bmp;
                            updateSessionAndNotification();
                        }
                    }
                }
                conn.disconnect();
            } catch (Exception ignored) {}
        }).start();
    }

    private void updateSessionAndNotification() {
        if (mediaSession == null) return;

        MediaMetadata.Builder mb = new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, curTitle)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, curArtist.isEmpty() ? "LocalBooru" : curArtist)
                .putString(MediaMetadata.METADATA_KEY_ALBUM, curAlbum)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, curDurationMs);
        Bitmap art = curCoverBmp != null ? curCoverBmp : appIconBmp();
        if (art != null) {
            mb.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, art);
            mb.putBitmap(MediaMetadata.METADATA_KEY_ART, art);
        }
        mediaSession.setMetadata(mb.build());

        long actions = PlaybackState.ACTION_PLAY
                | PlaybackState.ACTION_PAUSE
                | PlaybackState.ACTION_PLAY_PAUSE
                | PlaybackState.ACTION_SKIP_TO_NEXT
                | PlaybackState.ACTION_SKIP_TO_PREVIOUS
                | PlaybackState.ACTION_SEEK_TO
                | PlaybackState.ACTION_STOP;
        int state = curPlaying ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED;
        float speed = curPlaying ? 1.0f : 0.0f;
        int favIcon = curFavorite ? android.R.drawable.btn_star_big_on : android.R.drawable.btn_star_big_off;
        String favLabel = curFavorite ? "Убрать из избранного" : "В избранное";

        PlaybackState.Builder psb = new PlaybackState.Builder()
                .setActions(actions)
                .setState(state, curPositionMs, speed, SystemClock.elapsedRealtime())
                .addCustomAction(new PlaybackState.CustomAction.Builder(
                        ACTION_TOGGLE_FAV, favLabel, favIcon).build());
        mediaSession.setPlaybackState(psb.build());

        Notification notif = buildNotification();
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
            } else {
                startForeground(NOTIF_ID, notif);
            }
        } catch (Exception e) {
            NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) nm.notify(NOTIF_ID, notif);
        }
    }

    // Кастомное уведомление-плеер (RemoteViews): свой лейаут, как в YouTube Music,
    // вместо системного MediaStyle-шаблона. Медиасессия при этом остаётся активна
    // (локскрин/bluetooth, системные контролы), но уведомление не ссылается на неё.
    private Notification buildNotification() {
        int piFlags = PendingIntent.FLAG_UPDATE_CURRENT
                | (Build.VERSION.SDK_INT >= 23 ? PendingIntent.FLAG_IMMUTABLE : 0);

        Intent openIntent = new Intent(this, MainActivity.class);
        openIntent.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        PendingIntent contentPi = PendingIntent.getActivity(this, 0, openIntent, piFlags);

        PendingIntent favPi = servicePi(ACTION_TOGGLE_FAV, 4, piFlags);
        PendingIntent prevPi = servicePi(ACTION_PREV, 1, piFlags);
        PendingIntent ppPi = servicePi(ACTION_PLAY_PAUSE, 2, piFlags);
        PendingIntent nextPi = servicePi(ACTION_NEXT, 3, piFlags);
        PendingIntent stopPi = servicePi(ACTION_STOP, 5, piFlags);

        Bitmap art = curCoverBmp != null ? curCoverBmp : appIconBmp();

        RemoteViews collapsed = new RemoteViews(getPackageName(), R.layout.notif_collapsed);
        RemoteViews expanded = new RemoteViews(getPackageName(), R.layout.notif_expanded);
        applyNotificationViews(collapsed, art, contentPi, prevPi, ppPi, nextPi, favPi, stopPi, false);
        applyNotificationViews(expanded, art, contentPi, prevPi, ppPi, nextPi, favPi, stopPi, true);

        Notification.Builder nb = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);

        nb.setSmallIcon(android.R.drawable.ic_media_play)
                .setContentTitle(curTitle)
                .setContentText(curArtist.isEmpty() ? "LocalBooru" : curArtist)
                .setSubText(curAlbum.isEmpty() ? null : curAlbum)
                .setContentIntent(contentPi)
                .setOngoing(curPlaying)
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setCustomContentView(collapsed)
                .setCustomBigContentView(expanded);
        if (art != null) {
            nb.setLargeIcon(art);
        }
        return nb.build();
    }

    private void applyNotificationViews(RemoteViews rv, Bitmap art, PendingIntent contentPi,
                                        PendingIntent prevPi, PendingIntent ppPi, PendingIntent nextPi,
                                        PendingIntent favPi, PendingIntent stopPi, boolean expanded) {
        // Нет обложки трека — не дублируем системную иконку приложения в шапке уведомления.
        rv.setViewVisibility(R.id.cover, curCoverBmp != null ? View.VISIBLE : View.GONE);
        if (art != null) {
            rv.setImageViewBitmap(R.id.cover, art);
        }
        int adjText = adjTextColor(notifText, 0xFFF2F4F8);
        int adjSub = adjTextColor(notifSub, 0xFFB8BCC6);
        rv.setTextViewText(R.id.title, curTitle);
        rv.setTextViewText(R.id.artist, curArtist.isEmpty() ? "LocalBooru" : curArtist);
        rv.setTextColor(R.id.title, adjText);
        rv.setTextColor(R.id.artist, adjSub);
        rv.setImageViewBitmap(R.id.btn_pp, playButtonBmp());
        rv.setInt(R.id.btn_prev, "setColorFilter", adjText);
        rv.setInt(R.id.btn_next, "setColorFilter", adjText);
        rv.setOnClickPendingIntent(R.id.notif_root, contentPi);
        rv.setOnClickPendingIntent(R.id.btn_prev, prevPi);
        rv.setOnClickPendingIntent(R.id.btn_pp, ppPi);
        rv.setOnClickPendingIntent(R.id.btn_next, nextPi);
        if (expanded) {
            // btn_fav/btn_stop/progress есть только в expanded-лейауте.
            rv.setImageViewResource(R.id.btn_fav, curFavorite
                    ? R.drawable.ic_star_filled
                    : R.drawable.ic_star_outline);
            rv.setInt(R.id.btn_fav, "setColorFilter", curFavorite ? notifAccent : adjSub);
            rv.setInt(R.id.btn_stop, "setColorFilter", adjSub);
            rv.setOnClickPendingIntent(R.id.btn_fav, favPi);
            rv.setOnClickPendingIntent(R.id.btn_stop, stopPi);
            int maxSec = (int) Math.max(1, curDurationMs / 1000);
            int posSec = (int) Math.min(maxSec, curPositionMs / 1000);
            rv.setProgressBar(R.id.progress, maxSec, posSec, curDurationMs <= 0);
            rv.setColorStateList(R.id.progress, "setProgressTintList",
                    ColorStateList.valueOf(notifAccent));
            rv.setColorStateList(R.id.progress, "setProgressBackgroundTintList",
                    ColorStateList.valueOf((notifAccent & 0x00FFFFFF) | 0x40000000));
        }
    }

    private PendingIntent servicePi(String action, int reqCode, int flags) {
        Intent i = new Intent(this, MediaPlaybackService.class);
        i.setAction(action);
        return PendingIntent.getService(this, reqCode, i, flags);
    }

    private void createChannel() {
        if (Build.VERSION.SDK_INT >= 26) {
            NotificationChannel ch = new NotificationChannel(
                    CHANNEL_ID,
                    "LocalBooru Плеер",
                    NotificationManager.IMPORTANCE_LOW
            );
            ch.setDescription("Управление воспроизведением аудио в фоне");
            ch.setShowBadge(false);
            ch.setLockscreenVisibility(Notification.VISIBILITY_PUBLIC);
            NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) nm.createNotificationChannel(ch);
        }
    }

    private void requestAudioFocus() {
        if (audioManager == null) return;
        try {
            if (Build.VERSION.SDK_INT >= 26) {
                if (focusRequest == null) {
                    focusRequest = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                            .setAudioAttributes(new AudioAttributes.Builder()
                                    .setUsage(AudioAttributes.USAGE_MEDIA)
                                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                                    .build())
                            .setOnAudioFocusChangeListener(focusListener)
                            .build();
                }
                audioManager.requestAudioFocus(focusRequest);
            } else {
                audioManager.requestAudioFocus(focusListener, AudioManager.STREAM_MUSIC, AudioManager.AUDIOFOCUS_GAIN);
            }
        } catch (Exception ignored) {}
    }

    private void abandonAudioFocus() {
        if (audioManager == null) return;
        try {
            if (Build.VERSION.SDK_INT >= 26 && focusRequest != null) {
                audioManager.abandonAudioFocusRequest(focusRequest);
            } else {
                audioManager.abandonAudioFocus(focusListener);
            }
        } catch (Exception ignored) {}
    }

    private void acquireLocks() {
        try {
            if (wakeLock != null && !wakeLock.isHeld()) wakeLock.acquire();
        } catch (Exception ignored) {}
        try {
            if (wifiLock != null && !wifiLock.isHeld()) wifiLock.acquire();
        } catch (Exception ignored) {}
    }

    private void releaseLocks() {
        try {
            if (wakeLock != null && wakeLock.isHeld()) wakeLock.release();
        } catch (Exception ignored) {}
        try {
            if (wifiLock != null && wifiLock.isHeld()) wifiLock.release();
        } catch (Exception ignored) {}
    }

    private static String nonNull(String s) {
        return s == null ? "" : s;
    }

    private static String nonEmpty(String s, String fallback) {
        return (s == null || s.trim().isEmpty()) ? fallback : s.trim();
    }

    @Override
    public void onDestroy() {
        if (noisyRegistered) {
            try { unregisterReceiver(noisyReceiver); } catch (Exception ignored) {}
            noisyRegistered = false;
        }
        releaseLocks();
        abandonAudioFocus();
        if (mediaSession != null) {
            mediaSession.setActive(false);
            mediaSession.release();
            mediaSession = null;
        }
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
