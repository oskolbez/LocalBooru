package com.localbooru.app;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.app.NotificationManager;
import android.app.PictureInPictureParams;
import android.app.RemoteAction;
import android.graphics.drawable.Icon;
import java.util.ArrayList;
import java.util.List;
import android.content.res.Configuration;
import android.util.Rational;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.net.http.SslError;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowManager;
import android.webkit.JavascriptInterface;
import android.webkit.SslErrorHandler;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.TextView;

public class MainActivity extends Activity {
    private static final String PREFS = "localbooru_prefs";
    private static final String KEY_URL = "server_url";
    // Placeholder: set your LocalBooruServer address via "Change server address"
    // on the connection-error screen (e.g. http://<your-server>:8787).
    private static final String DEFAULT_URL = "http://127.0.0.1:8787";

    private static volatile MainActivity activeInstance = null;
    private static volatile boolean isAudioPlaying = false;

    private FrameLayout rootLayout;
    private WebView webView;
    private LinearLayout errorOverlay;
    private TextView errorMsg;
    private View customView;
    private WebChromeClient.CustomViewCallback customViewCallback;
    private volatile boolean videoPlaying = false;
    private volatile Rational pipAspect = new Rational(16, 9);
    private volatile String pipTitle = "";
    private volatile boolean loadFailed = false;
    private volatile boolean loadFinishedOk = false;
    private final Handler retryHandler = new Handler(Looper.getMainLooper());
    private final Runnable loadTimeoutRunnable = () -> {
        if (!loadFinishedOk && !loadFailed) {
            loadFailed = true;
            showError("Не удалось подключиться к " + getServerUrl()
                    + "\n\nПроверьте, что Tailscale включён и LocalBooruServer запущен на ПК.");
        }
    };
    private final Runnable autoRetryRunnable = new Runnable() {
        @Override
        public void run() {
            if (errorOverlay != null && errorOverlay.getVisibility() == View.VISIBLE) {
                reloadServer();
                retryHandler.postDelayed(this, 6000);
            }
        }
    };

    public static void dispatchMediaAction(final String action, final long seekMs) {
        final MainActivity act = activeInstance;
        if (act == null || act.webView == null) return;
        act.runOnUiThread(() -> {
            if (act.webView != null) {
                String js = "window.__nativeMediaAction && window.__nativeMediaAction('" + action + "'," + seekMs + ");";
                act.webView.evaluateJavascript(js, null);
            }
        });
    }

    private class NativeBridge {
        @JavascriptInterface
        public void updateMediaState(String title, String artist, String album, String coverUrl,
                                     boolean playing, boolean favorite, long durationMs, long positionMs) {
            dispatchUpdate(title, artist, album, coverUrl, playing, favorite, durationMs, positionMs,
                    0, 0, 0, 0, false);
        }

        // То же + цвета веб-темы extras'ами: надёжнее, чем отдельный theme-intent в фоне.
        @JavascriptInterface
        public void updateMediaStateEx(String title, String artist, String album, String coverUrl,
                                       boolean playing, boolean favorite, long durationMs, long positionMs,
                                       int accent, int text, int sub, int glyph) {
            dispatchUpdate(title, artist, album, coverUrl, playing, favorite, durationMs, positionMs,
                    accent, text, sub, glyph, true);
        }

        private void dispatchUpdate(String title, String artist, String album, String coverUrl,
                                    boolean playing, boolean favorite, long durationMs, long positionMs,
                                    int accent, int text, int sub, int glyph, boolean hasTheme) {
            isAudioPlaying = playing;
            Intent i = new Intent(MainActivity.this, MediaPlaybackService.class);
            i.setAction(MediaPlaybackService.ACTION_UPDATE);
            i.putExtra("title", title);
            i.putExtra("artist", artist);
            i.putExtra("album", album);
            i.putExtra("coverUrl", coverUrl);
            i.putExtra("playing", playing);
            i.putExtra("favorite", favorite);
            i.putExtra("durationMs", durationMs);
            i.putExtra("positionMs", positionMs);
            if (hasTheme) {
                i.putExtra("accent", accent);
                i.putExtra("text", text);
                i.putExtra("sub", sub);
                i.putExtra("glyph", glyph);
            }
            try {
                if (Build.VERSION.SDK_INT >= 26) {
                    startForegroundService(i);
                } else {
                    startService(i);
                }
            } catch (Exception ignored) {}
        }

        @JavascriptInterface
        public void stopMedia() {
            isAudioPlaying = false;
            Intent i = new Intent(MainActivity.this, MediaPlaybackService.class);
            i.setAction(MediaPlaybackService.ACTION_STOP);
            try {
                startService(i);
            } catch (Exception ignored) {}
            // Страховка: снимаем уведомление сразу, не дожидаясь сервиса.
            try {
                NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
                if (nm != null) nm.cancel(MediaPlaybackService.NOTIF_ID);
            } catch (Exception ignored) {}
        }

        // PiP: веб сообщает, что видео играет (тогда сворачивание приложения
        // уводит окно в картинка-в-картинке), и его аспект для окна PiP.
        @JavascriptInterface
        public void notifyVideoPlaying(final boolean playing) {
            videoPlaying = playing;
            runOnUiThread(() -> updatePipParams());
        }

        @JavascriptInterface
        public void setPipTitle(final String title) {
            pipTitle = title == null ? "" : title;
            if (videoPlaying) {
                runOnUiThread(() -> updatePipParams());
            }
        }

        @JavascriptInterface
        public void setVideoAspect(final int w, final int h) {
            if (w <= 0 || h <= 0) return;
            float r = w / (float) h;
            r = Math.max(1f / 2.39f, Math.min(2.39f, r));
            pipAspect = new Rational(Math.round(r * 1000), 1000);
            if (Build.VERSION.SDK_INT >= 31 && videoPlaying) {
                runOnUiThread(() -> updatePipParams());
            }
        }

        // Цвета уведомления из текущей веб-темы (акцент/текст/подпись/глиф кнопки).
        @JavascriptInterface
        public void setNotifTheme(int accent, int text, int sub, int glyph) {
            Intent i = new Intent(MainActivity.this, MediaPlaybackService.class);
            i.setAction(MediaPlaybackService.ACTION_THEME);
            i.putExtra("accent", accent);
            i.putExtra("text", text);
            i.putExtra("sub", sub);
            i.putExtra("glyph", glyph);
            try {
                startService(i);
            } catch (Exception ignored) {}
        }

        @JavascriptInterface
        public void setVideoFullscreen(final boolean enable, final boolean landscape) {
            runOnUiThread(() -> {
                Window win = getWindow();
                if (enable) {
                    setRequestedOrientation(landscape
                            ? ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                            : ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED);
                    win.getDecorView().setSystemUiVisibility(
                            View.SYSTEM_UI_FLAG_FULLSCREEN
                                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                                    | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);
                } else {
                    setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED);
                    win.getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_VISIBLE);
                }
            });
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        activeInstance = this;

        if (Build.VERSION.SDK_INT >= 33) {
            if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, 201);
            }
        }

        Window win = getWindow();
        win.addFlags(WindowManager.LayoutParams.FLAG_DRAWS_SYSTEM_BAR_BACKGROUNDS);
        win.setStatusBarColor(Color.parseColor("#181825"));
        win.setNavigationBarColor(Color.parseColor("#181825"));

        rootLayout = new FrameLayout(this);
        rootLayout.setBackgroundColor(Color.parseColor("#181825"));

        webView = new WebView(this);
        webView.setBackgroundColor(Color.parseColor("#181825"));
        WebSettings ws = webView.getSettings();
        ws.setJavaScriptEnabled(true);
        ws.setDomStorageEnabled(true);
        ws.setDatabaseEnabled(true);
        ws.setMediaPlaybackRequiresUserGesture(false);
        ws.setLoadWithOverviewMode(true);
        ws.setUseWideViewPort(true);
        ws.setCacheMode(WebSettings.LOAD_DEFAULT);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) {
            ws.setMixedContentMode(WebSettings.MIXED_CONTENT_ALWAYS_ALLOW);
        }

        webView.addJavascriptInterface(new NativeBridge(), "LocalBooruNative");

        webView.setWebViewClient(new WebViewClient() {
            @Override
            public void onPageStarted(WebView view, String url, Bitmap favicon) {
                super.onPageStarted(view, url, favicon);
                loadFailed = false;
                loadFinishedOk = false;
                retryHandler.removeCallbacks(loadTimeoutRunnable);
                retryHandler.postDelayed(loadTimeoutRunnable, 12000);
            }

            @Override
            public void onPageFinished(WebView view, String url) {
                super.onPageFinished(view, url);
                retryHandler.removeCallbacks(loadTimeoutRunnable);
                if (!loadFailed) {
                    loadFinishedOk = true;
                    stopAutoRetry();
                    errorOverlay.setVisibility(View.GONE);
                }
                // При сетевой ошибке onPageFinished тоже вызывается (страница
                // ошибки WebView) — оверлей в этом случае не трогаем, иначе он
                // моргнёт и спрячется за дефолтной страницей ошибки.
            }

            @Override
            public void onReceivedError(WebView view, WebResourceRequest req, WebResourceError err) {
                super.onReceivedError(view, req, err);
                if (req != null && req.isForMainFrame()) {
                    loadFailed = true;
                    retryHandler.removeCallbacks(loadTimeoutRunnable);
                    showError("Не удалось подключиться к " + getServerUrl()
                            + "\n\nПроверьте, что Tailscale включён и LocalBooruServer запущен на ПК.");
                }
            }

            @Override
            public void onReceivedSslError(WebView view, SslErrorHandler handler, SslError error) {
                handler.proceed();
            }
        });

        webView.setWebChromeClient(new WebChromeClient() {
            @Override
            public void onShowCustomView(View view, CustomViewCallback callback) {
                if (customView != null) {
                    callback.onCustomViewHidden();
                    return;
                }
                customView = view;
                customViewCallback = callback;
                rootLayout.addView(customView, new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
                webView.setVisibility(View.GONE);
                setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE);
                win.getDecorView().setSystemUiVisibility(
                        View.SYSTEM_UI_FLAG_FULLSCREEN
                                | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                                | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);
            }

            @Override
            public void onHideCustomView() {
                if (customView == null) return;
                rootLayout.removeView(customView);
                customView = null;
                if (customViewCallback != null) {
                    customViewCallback.onCustomViewHidden();
                    customViewCallback = null;
                }
                webView.setVisibility(View.VISIBLE);
                setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED);
                win.getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_VISIBLE);
            }
        });

        rootLayout.addView(webView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        errorOverlay = new LinearLayout(this);
        errorOverlay.setOrientation(LinearLayout.VERTICAL);
        errorOverlay.setGravity(Gravity.CENTER);
        errorOverlay.setBackgroundColor(Color.parseColor("#181825"));
        errorOverlay.setPadding(64, 64, 64, 64);
        errorOverlay.setVisibility(View.GONE);

        TextView title = new TextView(this);
        title.setText("LocalBooru");
        title.setTextSize(24);
        title.setTextColor(Color.parseColor("#89B4FA"));
        title.setGravity(Gravity.CENTER);
        errorOverlay.addView(title);

        errorMsg = new TextView(this);
        errorMsg.setTextSize(14);
        errorMsg.setTextColor(Color.parseColor("#CDD6F4"));
        errorMsg.setGravity(Gravity.CENTER);
        errorMsg.setPadding(0, 28, 0, 36);
        errorOverlay.addView(errorMsg);

        Button retryBtn = new Button(this);
        retryBtn.setText("Повторить подключение");
        retryBtn.setOnClickListener(v -> reloadServer());
        errorOverlay.addView(retryBtn);

        Button urlBtn = new Button(this);
        urlBtn.setText("Изменить адрес сервера");
        urlBtn.setOnClickListener(v -> showServerUrlDialog());
        errorOverlay.addView(urlBtn);

        rootLayout.addView(errorOverlay, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        setContentView(rootLayout);
        webView.loadUrl(getServerUrl());
    }

    private String getServerUrl() {
        SharedPreferences sp = getSharedPreferences(PREFS, MODE_PRIVATE);
        return sp.getString(KEY_URL, DEFAULT_URL);
    }

    private void showError(String msg) {
        runOnUiThread(() -> {
            errorMsg.setText(msg);
            errorOverlay.setVisibility(View.VISIBLE);
            startAutoRetry();
        });
    }

    private void startAutoRetry() {
        retryHandler.removeCallbacks(autoRetryRunnable);
        retryHandler.postDelayed(autoRetryRunnable, 6000);
    }

    private void stopAutoRetry() {
        retryHandler.removeCallbacks(autoRetryRunnable);
    }

    private void reloadServer() {
        loadFailed = false;
        loadFinishedOk = false;
        retryHandler.removeCallbacks(loadTimeoutRunnable);
        retryHandler.postDelayed(loadTimeoutRunnable, 12000);
        webView.loadUrl(getServerUrl());
    }

    private void showServerUrlDialog() {
        EditText input = new EditText(this);
        input.setText(getServerUrl());
        input.setSingleLine(true);
        new AlertDialog.Builder(this)
                .setTitle("Адрес LocalBooruServer")
                .setView(input)
                .setPositiveButton("Сохранить", (d, w) -> {
                    String u = input.getText().toString().trim();
                    if (!u.isEmpty()) {
                        if (!u.startsWith("http://") && !u.startsWith("https://")) {
                            u = "http://" + u;
                        }
                        getSharedPreferences(PREFS, MODE_PRIVATE).edit().putString(KEY_URL, u).apply();
                        reloadServer();
                    }
                })
                .setNegativeButton("Отмена", null)
                .show();
    }

    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE || keyCode == KeyEvent.KEYCODE_HEADSETHOOK) {
            dispatchMediaAction("toggle", 0);
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_MEDIA_PLAY) {
            dispatchMediaAction("play", 0);
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_MEDIA_PAUSE) {
            dispatchMediaAction("pause", 0);
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_MEDIA_NEXT) {
            dispatchMediaAction("next", 0);
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_MEDIA_PREVIOUS) {
            dispatchMediaAction("prev", 0);
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_BACK) {
            if (customView != null) {
                webView.getWebChromeClient().onHideCustomView();
                return true;
            }
            webView.evaluateJavascript(
                "(function(){"
                + "var np=document.getElementById('now-playing');if(np&&np.classList.contains('open')){np.classList.remove('open');return '1';}"
                + "var fs=document.getElementById('filter-sheet');if(fs&&fs.classList.contains('open')){fs.classList.remove('open');return '1';}"
                + "var v=document.getElementById('viewer');if(v&&v.classList.contains('open')){closeViewer();return '1';}"
                + "var d=document.getElementById('tags-drawer');if(d&&d.classList.contains('open')){d.classList.remove('open');return '1';}"
                + "return '0';})()",
                val -> {
                    if (!"\"1\"".equals(val)) {
                        runOnUiThread(() -> {
                            // Keep Activity & WebView alive in background if audio is playing!
                            if (isAudioPlaying) {
                                moveTaskToBack(true);
                            } else {
                                finish();
                            }
                        });
                    }
                }
            );
            return true;
        }
        return super.onKeyDown(keyCode, event);
    }

    // Параметры PiP: аспект видео + экшены для системного меню PiP
    // (prev/play-pause/next — как в YouTube; развернуть/закрыть/в фон даёт система).
    private PictureInPictureParams makePipParams(boolean autoEnter) {
        PictureInPictureParams.Builder b = new PictureInPictureParams.Builder()
                .setAspectRatio(pipAspect);
        if (Build.VERSION.SDK_INT >= 31) {
            b.setAutoEnterEnabled(autoEnter);
            b.setSeamlessResizeEnabled(true);
            if (!pipTitle.isEmpty()) b.setTitle(pipTitle);
        }
        b.setActions(pipActions());
        return b.build();
    }

    private List<RemoteAction> pipActions() {
        List<RemoteAction> actions = new ArrayList<>();
        actions.add(new RemoteAction(
                Icon.createWithResource(this, android.R.drawable.ic_media_previous),
                "Предыдущее", "Предыдущее",
                pipServicePi(MediaPlaybackService.ACTION_PREV, 11)));
        actions.add(new RemoteAction(
                Icon.createWithResource(this, videoPlaying
                        ? android.R.drawable.ic_media_pause
                        : android.R.drawable.ic_media_play),
                videoPlaying ? "Пауза" : "Играть",
                videoPlaying ? "Пауза" : "Играть",
                pipServicePi(MediaPlaybackService.ACTION_PLAY_PAUSE, 12)));
        actions.add(new RemoteAction(
                Icon.createWithResource(this, android.R.drawable.ic_media_next),
                "Следующее", "Следующее",
                pipServicePi(MediaPlaybackService.ACTION_NEXT, 13)));
        return actions;
    }

    private android.app.PendingIntent pipServicePi(String action, int reqCode) {
        Intent i = new Intent(this, MediaPlaybackService.class);
        i.setAction(action);
        int flags = android.app.PendingIntent.FLAG_UPDATE_CURRENT
                | (Build.VERSION.SDK_INT >= 23 ? android.app.PendingIntent.FLAG_IMMUTABLE : 0);
        return android.app.PendingIntent.getService(this, reqCode, i, flags);
    }

    private void updatePipParams() {
        if (Build.VERSION.SDK_INT < 26) return;
        try {
            setPictureInPictureParams(makePipParams(videoPlaying));
        } catch (Exception ignored) {}
    }

    // Home/свайп вверх при играющем видео — окно уходит в PiP (как в YouTube).
    // На API 31+ то же самое делает autoEnter из updatePipParams (плавный жест).
    @Override
    protected void onUserLeaveHint() {
        super.onUserLeaveHint();
        if (Build.VERSION.SDK_INT >= 26 && videoPlaying && !isInPictureInPictureMode()) {
            try {
                enterPictureInPictureMode(makePipParams(true));
            } catch (Exception ignored) {}
        }
    }

    @Override
    public void onPictureInPictureModeChanged(boolean isInPip, Configuration newConfig) {
        super.onPictureInPictureModeChanged(isInPip, newConfig);
        if (webView != null) {
            webView.evaluateJavascript(
                    "window.__lbPipMode && window.__lbPipMode(" + isInPip + ");", null);
        }
    }

    @Override
    protected void onPause() {
        super.onPause();
        // Do NOT call webView.onPause() / pauseTimers() so audio keeps playing in background & lockscreen!
    }

    @Override
    protected void onDestroy() {
        retryHandler.removeCallbacksAndMessages(null);
        if (activeInstance == this) {
            activeInstance = null;
        }
        Intent i = new Intent(this, MediaPlaybackService.class);
        i.setAction(MediaPlaybackService.ACTION_STOP);
        try { startService(i); } catch (Exception ignored) {}
        super.onDestroy();
    }
}
