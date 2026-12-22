package com.bourn.agent;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.media.MediaRecorder;
import android.os.Bundle;
import android.os.Environment;
import android.webkit.JavascriptInterface;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;

public class MainActivity extends Activity {

    private WebView web;
    private MediaRecorder recorder;
    private String audioPath;
    private boolean recording = false;

    @SuppressLint("SetJavaScriptEnabled")
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        web = new WebView(this);
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setAllowFileAccess(true);
        s.setAllowContentAccess(true);
        web.setWebViewClient(new WebViewClient());
        web.addJavascriptInterface(new Bridge(), "Bourn");
        web.loadUrl("file:///android_asset/index.html");
        setContentView(web);
    }

    @Override
    public void onBackPressed() {
        if (recording) {
            try { recorder.stop(); recorder.release(); } catch (Exception ignored) { }
            recorder = null;
            recording = false;
        }
        finish();
    }

    private String sh(String cmd) {
        try {
            // bourn binary shipped to PATH by the launcher script; fall back to app dir
            Process p = new ProcessBuilder("sh", "-c", cmd)
                    .redirectErrorStream(true)
                    .start();
            StringBuilder out = new StringBuilder();
            try (InputStream in = p.getInputStream();
                 BufferedReader r = new BufferedReader(new InputStreamReader(in, StandardCharsets.UTF_8))) {
                String line;
                int n = 0;
                while ((line = r.readLine()) != null && n < 400) {
                    out.append(line).append('\n');
                    n++;
                }
            }
            return out.length() > 0 ? out.toString().trim() : "(لا مخرج)";
        } catch (Exception e) {
            return "ERR: " + e.getMessage();
        }
    }

    private class Bridge {

        @JavascriptInterface
        public String exec(String prompt) {
            // Non-interactive one-shot through the installed bourn CLI
            String safe = prompt.replace("\"", "\\\"");
            String cmd = "bourn -p \"" + safe + "\" --auto-approve 2>&1";
            String r = sh(cmd);
            return r.length() > 6000 ? r.substring(0, 6000) + "\n…(مقتطع)" : r;
        }

        @JavascriptInterface
        public String setMode(String mode) {
            if ("root".equals(mode)) {
                return sh("bourn_mode_root=1; echo 'ROOT — كل شيء ينفذ بلا سؤال'");
            }
            return "الوضع: " + mode;
        }

        @JavascriptInterface
        public String status() {
            String v = sh("bourn --help 2>&1 | head -1");
            if (v.startsWith("ERR") || v.contains("not found")) {
                return "ERR: bourn غير مثبّت على الجهاز";
            }
            return v;
        }

        @JavascriptInterface
        public String magicStart() {
            if (recording) return "ERR: يسجّل بالفعل";
            File dir = new File(Environment.getExternalStoragePublicDirectory(
                    Environment.DIRECTORY_MUSIC), "BOURN");
            if (!dir.exists()) dir.mkdirs();
            audioPath = new File(dir, "magic_" + System.currentTimeMillis() + ".m4a").getAbsolutePath();
            try {
                recorder = new MediaRecorder();
                recorder.setAudioSource(MediaRecorder.AudioSource.MIC);
                recorder.setOutputFormat(MediaRecorder.OutputFormat.MPEG_4);
                recorder.setAudioEncoder(MediaRecorder.AudioEncoder.AAC);
                recorder.setAudioEncodingBitRate(128000);
                recorder.setAudioSamplingRate(44100);
                recorder.setOutputFile(audioPath);
                recorder.prepare();
                recorder.start();
                recording = true;
                return "⏺ يسجّل الآن — اضغط للإيقاف";
            } catch (Exception e) {
                recording = false;
                return "ERR: فشل الميكروفون — " + e.getMessage();
            }
        }

        @JavascriptInterface
        public String magicStop() {
            if (!recording) return "ERR: لا تسجيل جارٍ";
            try {
                recorder.stop();
                recorder.release();
            } catch (Exception ignored) { }
            recorder = null;
            recording = false;

            File f = new File(audioPath);
            if (!f.exists() || f.length() < 1000) {
                return "ERR: التسجيل فارغ";
            }
            // تنفيذ الطلب الصوتي عبر bourn مع المرفق الصوتي
            String cmd = "bourn -p \"[magic] اسمع المقطع الصوتي المرفق واستخرج طلبي ونفّذه: "
                    + audioPath + "\" --attach \"" + audioPath + "\" --auto-approve 2>&1";
            String r = sh(cmd);
            f.delete();
            return r.length() > 6000 ? r.substring(0, 6000) + "\n…(مقتطع)" : r;
        }
    }
}
