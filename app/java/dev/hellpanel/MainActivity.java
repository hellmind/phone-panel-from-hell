package dev.hellpanel;

import android.app.Activity;
import android.content.Context;
import android.graphics.Color;
import android.os.Bundle;
import android.os.Handler;
import android.os.Vibrator;
import android.view.View;
import android.view.WindowManager;
import android.webkit.JavascriptInterface;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;

/**
 * HellPanel: shows the hellpanel agent's page full screen.
 * - Origins in order of preference (Config.ORIGINS, set at build time: USB via adb reverse = 127.0.0.1 first, then
 *   Wi-Fi). Every 10 s: if the current origin is down and another answers, switch; if a preferred one comes back,
 *   switch to it.
 * - Keeps a copy of the last page: if the PC is off when the phone boots, the copy is shown (it has the "PC is off"
 *   screen with its power-on button) and it reconnects by itself when the agent is back.
 * - JS bridge "HellPanel": brightness(0..1, or -1 = system), vibrate(ms), reload() (page version changed).
 */
public class MainActivity extends Activity {
    static final String[] ORIGINS = Config.ORIGINS;
    static final int CHECK_MS = 10000;

    WebView web;
    final Handler h = new Handler();
    String current = null;  // origin of the loaded page (null: nothing, or the saved copy)
    volatile boolean checking = false;

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON
                | WindowManager.LayoutParams.FLAG_FULLSCREEN
                | WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED
                | WindowManager.LayoutParams.FLAG_DISMISS_KEYGUARD
                | WindowManager.LayoutParams.FLAG_TURN_SCREEN_ON);
        web = new WebView(this);
        web.setBackgroundColor(Color.rgb(0, 0, 0xaa));
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setMediaPlaybackRequiresUserGesture(false);
        s.setCacheMode(WebSettings.LOAD_NO_CACHE);
        web.addJavascriptInterface(new Bridge(), "HellPanel");
        web.setWebViewClient(new WebViewClient() {
            @Override
            public void onReceivedError(WebView v, int code, String desc, String url) {
                // the page did not load: show the copy; the periodic check retries
                if (current != null && url != null && url.startsWith(current)) {
                    current = null;
                    showCopy();
                }
            }
        });
        setContentView(web);
        immersive();
        showCopy();
        h.post(check);
    }

    void immersive() {
        web.setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY | View.SYSTEM_UI_FLAG_FULLSCREEN
                | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION);
    }

    @Override
    public void onWindowFocusChanged(boolean focus) {
        super.onWindowFocusChanged(focus);
        if (focus) immersive();
    }

    @Override
    protected void onDestroy() {
        // a destroyed activity's WebView keeps running JS (and its SSE stream) unless destroyed explicitly
        h.removeCallbacksAndMessages(null);
        web.destroy();
        super.onDestroy();
    }

    @Override
    public void onBackPressed() {
        // it is the launcher: back does nothing
    }

    File copyFile() {
        return new File(getFilesDir(), "panel.html");
    }

    /** Shows the last saved copy (or a minimal message if none was ever saved). */
    void showCopy() {
        String html = null;
        try {
            html = new String(readAll(new FileInputStream(copyFile())), "UTF-8");
        } catch (Exception e) {
            // never saved
        }
        if (html == null) {
            html = "<body style='margin:0;background:#000;color:#55ffff;font:7vh monospace;display:flex;"
                    + "align-items:center;justify-content:center;height:100vh'>Looking for the PC…</body>";
        }
        web.loadDataWithBaseURL(ORIGINS[0] + "/", html, "text/html", "UTF-8", null);
    }

    static byte[] readAll(InputStream in) throws Exception {
        ByteArrayOutputStream o = new ByteArrayOutputStream();
        byte[] b = new byte[16384];
        int n;
        while ((n = in.read(b)) > 0) o.write(b, 0, n);
        in.close();
        return o.toByteArray();
    }

    static boolean answers(String origin) {
        try {
            HttpURLConnection c = (HttpURLConnection) new URL(origin + "/api/health").openConnection();
            c.setConnectTimeout(1500);
            c.setReadTimeout(1500);
            c.setUseCaches(false);
            int r = c.getResponseCode();
            c.disconnect();
            return r == 200;
        } catch (Exception e) {
            return false;
        }
    }

    /** Every 10 s: pick the origin (first one that answers) and load it if it changed. Network on another thread. */
    final Runnable check = new Runnable() {
        public void run() {
            h.postDelayed(this, CHECK_MS);
            if (checking) return;
            checking = true;
            final String loaded = current;
            new Thread() {
                public void run() {
                    String chosen = null;
                    for (String o : ORIGINS) {
                        if (answers(o)) { chosen = o; break; }
                    }
                    final String e = chosen;
                    if (e != null && !e.equals(loaded)) saveCopy(e);
                    h.post(new Runnable() {
                        public void run() {
                            checking = false;
                            if (e != null && !e.equals(current)) {
                                current = e;
                                web.loadUrl(e + "/");
                            }
                        }
                    });
                }
            }.start();
        }
    };

    void saveCopy(String origin) {
        try {
            HttpURLConnection c = (HttpURLConnection) new URL(origin + "/").openConnection();
            c.setConnectTimeout(3000);
            c.setReadTimeout(10000);
            if (c.getResponseCode() != 200) return;
            byte[] b = readAll(c.getInputStream());
            File t = new File(getFilesDir(), "panel.tmp");
            FileOutputStream o = new FileOutputStream(t);
            o.write(b);
            o.close();
            t.renameTo(copyFile());
        } catch (Exception e) {
            // keep the previous copy
        }
    }

    class Bridge {
        @JavascriptInterface
        public void brightness(final float v) {
            h.post(new Runnable() {
                public void run() {
                    WindowManager.LayoutParams lp = getWindow().getAttributes();
                    lp.screenBrightness = v < 0 ? WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
                            : Math.max(0.01f, Math.min(1f, v));
                    getWindow().setAttributes(lp);
                }
            });
        }

        @JavascriptInterface
        public void vibrate(int ms) {
            Vibrator vb = (Vibrator) getSystemService(Context.VIBRATOR_SERVICE);
            if (vb != null) vb.vibrate(Math.min(ms, 5000));
        }

        /** The page version changed: load it again from the agent (not the old copy). */
        @JavascriptInterface
        public void reload() {
            h.post(new Runnable() {
                public void run() {
                    current = null;
                    h.removeCallbacks(check);
                    h.post(check);
                }
            });
        }

        @JavascriptInterface
        public String version() {
            return "1";
        }
    }
}
