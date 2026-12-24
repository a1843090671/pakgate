// 打包酱安卓壳：把网页版装进 WebView，离线可用，解包结果存到「下载/pakgate」。
// 只用系统 API，不依赖 AndroidX，也不申请任何权限（页面从本地资源加载，不联网）。
package com.pakgate.app;

import android.app.Activity;
import android.content.ContentProviderOperation;
import android.content.ContentProviderResult;
import android.content.ContentValues;
import android.content.Intent;
import android.database.Cursor;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.DocumentsContract;
import android.provider.MediaStore;
import android.provider.Settings;
import android.util.Base64;
import android.view.ViewGroup;
import android.webkit.JavascriptInterface;
import android.webkit.ValueCallback;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

public class MainActivity extends Activity {
    private static final int REQ_PICK = 1001;
    private static final int REQ_TREE = 1002;
    private static final String LOCAL_HOST = "appassets.local";

    private WebView web;
    private ValueCallback<Uri[]> fileCallback;

    // 保存任务：页面把 zip 切成小块送进来，这里按顺序写进 MediaStore
    private static class SaveJob {
        Uri uri;
        OutputStream out;
    }

    private final Map<String, SaveJob> jobs = new HashMap<>();
    private int seq = 0;

    // 打包时按顺序读文件：每个文件一个流，读完就关
    private final Map<String, InputStream> readers = new HashMap<>();
    private int readerSeq = 0;

    // 原生内核（libpakgate_jni.so）：解 pakgate 包和 zip/7z/rar/tar/gz 等通用格式
    private static boolean nativeOk = false;
    private static String nativeLoadError = "";
    static {
        try {
            System.loadLibrary("pakgate_jni");
            nativeOk = true;
        } catch (Throwable t) {
            nativeOk = false;
            nativeLoadError = t.toString();
        }
    }
    private static native String nativeVersion();
    private static native String nativeProgress();
    private static native String nativeInspect(String pkgPath, String keyPath);
    private static native String nativeUnpack(String pkgPath, String keyPath, String password, String outRoot);
    private static native String nativePack(String srcRoot, String enginePath, String keyPath, String password, boolean sfx, String openerPath);

    // 最近一次选中的文件：显示名 -> content:// 地址
    private final Object pickLock = new Object();
    private final Map<String, Uri> pickedUris = new LinkedHashMap<>();
    // 已经拷进 cacheDir/in 的临时文件：显示名 -> 本地路径
    private final Map<String, String> staged = new HashMap<>();
    // 原生解包的最终结果：evaluateJavascript 回调偶尔会丢（比如页面在后台），页面轮询这里兜底
    private final Object resultLock = new Object();
    private String pendingResult = "";
    // 当前任务阶段（给页面显示进度）：idle / stage（拷进缓存）/ unpack（原生解压）/ publish（写入下载目录）
    private volatile String jobPhase = "idle";
    private volatile long stageDone = 0;
    private volatile long stageTotal = 0;
    private final AtomicLong pubDone = new AtomicLong();
    private final AtomicLong pubTotal = new AtomicLong();
    // 打包选中的树（SAF）：打包时先拷进缓存再交给原生内核
    private volatile Uri packTree = null;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        web = new WebView(this);
        web.setBackgroundColor(Color.rgb(0xf6, 0xf3, 0xee));

        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setAllowFileAccess(false);
        // 选文件拿到的是 content:// 授权，这里必须放行，否则 input[type=file] 读不到
        s.setAllowContentAccess(true);
        s.setSupportZoom(false);
        s.setBuiltInZoomControls(false);
        s.setTextZoom(100);

        web.setWebViewClient(new WebViewClient() {
            @Override
            public WebResourceResponse shouldInterceptRequest(WebView view, WebResourceRequest req) {
                Uri u = req.getUrl();
                if (!LOCAL_HOST.equals(u.getHost())) return null;
                String path = u.getPath();
                if (path == null || path.isEmpty() || "/".equals(path)) path = "/index.html";
                try {
                    InputStream in = getAssets().open(path.substring(1));
                    return new WebResourceResponse(mimeOf(path), "utf-8", in);
                } catch (IOException e) {
                    return new WebResourceResponse("text/plain", "utf-8",
                            new ByteArrayInputStream("not found".getBytes()));
                }
            }

            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest req) {
                Uri u = req.getUrl();
                if (LOCAL_HOST.equals(u.getHost())) return false;
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, u));
                } catch (Exception ignored) {
                }
                return true;
            }
        });

        web.setWebChromeClient(new WebChromeClient() {
            @Override
            public boolean onShowFileChooser(WebView view, ValueCallback<Uri[]> cb,
                                             FileChooserParams params) {
                if (fileCallback != null) {
                    fileCallback.onReceiveValue(null);
                }
                fileCallback = cb;
                Intent i = new Intent(Intent.ACTION_GET_CONTENT);
                i.addCategory(Intent.CATEGORY_OPENABLE);
                i.setType("*/*");
                i.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
                try {
                    startActivityForResult(Intent.createChooser(i, "选择包或钥匙"), REQ_PICK);
                    return true;
                } catch (Exception e) {
                    fileCallback = null;
                    return false;
                }
            }
        });

        web.addJavascriptInterface(new Bridge(), "PGAndroid");
        setContentView(web);
        web.loadUrl("https://" + LOCAL_HOST + "/index.html");
    }

    private static String mimeOf(String path) {
        if (path.endsWith(".html")) return "text/html";
        if (path.endsWith(".png")) return "image/png";
        if (path.endsWith(".svg")) return "image/svg+xml";
        if (path.endsWith(".json")) return "application/json";
        return "application/octet-stream";
    }

    @Override
    protected void onActivityResult(int req, int res, Intent data) {
        if (req == REQ_TREE) {
            if (res == RESULT_OK && data != null && data.getData() != null) {
                final Uri tree = data.getData();
                packTree = tree;
                new Thread(() -> {
                    final String json = listTree(tree);
                    runOnUiThread(() -> {
                        if (web != null) {
                            web.evaluateJavascript(
                                    "window.__pgFolderResult && window.__pgFolderResult(" +
                                            JSONObject.quote(json) + ")", null);
                        }
                    });
                }).start();
            } else {
                runOnUiThread(() -> {
                    if (web != null) {
                        web.evaluateJavascript(
                                "window.__pgFolderResult && window.__pgFolderResult('{\"error\":\"没选文件夹\"}')",
                                null);
                    }
                });
            }
            return;
        }
        if (req != REQ_PICK) {
            super.onActivityResult(req, res, data);
            return;
        }
        Uri[] result = null;
        if (res == RESULT_OK && data != null) {
            if (data.getClipData() != null) {
                int n = data.getClipData().getItemCount();
                result = new Uri[n];
                for (int i = 0; i < n; i++) {
                    result[i] = data.getClipData().getItemAt(i).getUri();
                }
            } else if (data.getData() != null) {
                result = new Uri[]{data.getData()};
            }
        }
        // 先记下选中的文件再回调页面：页面拿到文件后可能马上调原生接口
        if (result != null) {
            recordPicked(result);
        }
        if (fileCallback != null) {
            fileCallback.onReceiveValue(result);
            fileCallback = null;
        }
    }

    // 记住选中的文件（钥匙是单独一次选的，所以按名字累积，不清空之前的包）
    private void recordPicked(Uri[] uris) {
        synchronized (pickLock) {
            for (Uri u : uris) {
                String n = displayName(u);
                if (n == null || n.isEmpty()) continue;
                String old = staged.remove(n);
                if (old != null) {
                    new File(old).delete();
                }
                pickedUris.put(n, u);
            }
        }
    }

    private String displayName(Uri uri) {
        Cursor c = null;
        try {
            c = getContentResolver().query(uri,
                    new String[]{android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null);
            if (c != null && c.moveToFirst() && !c.isNull(0)) {
                String n = c.getString(0);
                if (n != null && !n.isEmpty()) return safeName(n);
            }
        } catch (Exception ignored) {
        } finally {
            if (c != null) c.close();
        }
        String seg = uri.getLastPathSegment();
        if (seg == null || seg.isEmpty()) return null;
        int slash = Math.max(seg.lastIndexOf('/'), seg.lastIndexOf(':'));
        if (slash >= 0 && slash + 1 < seg.length()) seg = seg.substring(slash + 1);
        return safeName(seg);
    }

    private static String safeName(String name) {
        String s = name.replace('/', '_').replace('\\', '_').replace("\u0000", "");
        if (s.isEmpty() || ".".equals(s) || "..".equals(s)) return "file";
        return s;
    }

    private Uri resolvePicked(String name) {
        synchronized (pickLock) {
            Uri u = pickedUris.get(name);
            if (u != null) return u;
            for (Map.Entry<String, Uri> e : pickedUris.entrySet()) {
                if (e.getKey().equalsIgnoreCase(name)) return e.getValue();
            }
            return null;
        }
    }

    // 把选中的 content:// 拷进 cacheDir/in（原生内核只认文件路径）；同一个文件只拷一次
    private String stageInput(String name) {
        if (name == null || name.isEmpty()) return null;
        synchronized (pickLock) {
            String done = staged.get(name);
            if (done != null && new File(done).exists()) return done;
        }
        Uri uri = resolvePicked(name);
        if (uri == null) return null;
        File dir = new File(getCacheDir(), "in");
        boolean fresh = false;
        synchronized (pickLock) {
            if (staged.isEmpty()) fresh = true;
        }
        if (fresh) deleteTree(dir);
        if (!dir.exists() && !dir.mkdirs()) return null;
        File dst = new File(dir, safeName(name));
        File tmp = new File(dir, safeName(name) + ".part");
        stageTotal = uriSize(uri);
        stageDone = 0;
        jobPhase = "stage";
        try (InputStream in = getContentResolver().openInputStream(uri);
             OutputStream out = new FileOutputStream(tmp)) {
            if (in == null) return null;
            byte[] buf = new byte[1 << 20];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
                stageDone += n;
            }
            out.flush();
        } catch (Exception e) {
            tmp.delete();
            return null;
        }
        if (dst.exists()) dst.delete();
        if (!tmp.renameTo(dst)) {
            tmp.delete();
            return null;
        }
        synchronized (pickLock) {
            staged.put(name, dst.getAbsolutePath());
        }
        return dst.getAbsolutePath();
    }

    private long uriSize(Uri uri) {
        Cursor c = null;
        try {
            c = getContentResolver().query(uri,
                    new String[]{android.provider.OpenableColumns.SIZE}, null, null, null);
            if (c != null && c.moveToFirst() && !c.isNull(0)) return c.getLong(0);
        } catch (Exception ignored) {
        } finally {
            if (c != null) c.close();
        }
        return 0;
    }

    private static void deleteTree(File f) {
        if (f == null || !f.exists()) return;
        File[] kids = f.listFiles();
        if (kids != null) {
            for (File k : kids) deleteTree(k);
        }
        f.delete();
    }

    private static String guessMime(String name) {
        String lower = name.toLowerCase();
        if (lower.endsWith(".txt") || lower.endsWith(".md") || lower.endsWith(".log")) return "text/plain";
        if (lower.endsWith(".jpg") || lower.endsWith(".jpeg")) return "image/jpeg";
        if (lower.endsWith(".png")) return "image/png";
        if (lower.endsWith(".gif")) return "image/gif";
        if (lower.endsWith(".webp")) return "image/webp";
        if (lower.endsWith(".mp4")) return "video/mp4";
        if (lower.endsWith(".mp3")) return "audio/mpeg";
        if (lower.endsWith(".pdf")) return "application/pdf";
        if (lower.endsWith(".zip")) return "application/zip";
        if (lower.endsWith(".apk")) return "application/vnd.android.package-archive";
        return "application/octet-stream";
    }

    // 把一个本地文件写进 MediaStore 的「下载/pakgate/...」，返回 content:// 地址
    private String publishFile(File f, String name, String relPath, AtomicLong progress) {
        Uri uri = null;
        try {
            ContentValues cv = new ContentValues();
            cv.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
            cv.put(MediaStore.MediaColumns.MIME_TYPE, guessMime(name));
            cv.put(MediaStore.MediaColumns.RELATIVE_PATH, relPath);
            cv.put(MediaStore.MediaColumns.IS_PENDING, 1);
            uri = getContentResolver().insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, cv);
            if (uri == null) return "";
            try (InputStream in = new FileInputStream(f);
                 OutputStream out = getContentResolver().openOutputStream(uri)) {
                if (out == null) {
                    getContentResolver().delete(uri, null, null);
                    return "";
                }
                byte[] buf = new byte[1 << 20];
                int n;
                while ((n = in.read(buf)) > 0) {
                    out.write(buf, 0, n);
                    if (progress != null) progress.addAndGet(n);
                }
                out.flush();
            }
            ContentValues done = new ContentValues();
            done.put(MediaStore.MediaColumns.IS_PENDING, 0);
            getContentResolver().update(uri, done, null, null);
            return uri.toString();
        } catch (Exception e) {
            if (uri != null) {
                try {
                    getContentResolver().delete(uri, null, null);
                } catch (Exception ignored) {
                }
            }
            return "";
        }
    }

    private static class PubTask {
        final File file;
        final String rel;
        final long size;

        PubTask(File file, String rel, long size) {
            this.file = file;
            this.rel = rel;
            this.size = size;
        }
    }

    // 把解压出来的目录列成待写入清单，顺便算总字节数（给进度条用）
    private long collectPubTasks(File dir, String relPath, List<PubTask> out) {
        long total = 0;
        File[] kids = dir.listFiles();
        if (kids == null) return 0;
        Arrays.sort(kids, (a, b) -> a.getName().compareTo(b.getName()));
        for (File k : kids) {
            if (k.isDirectory()) {
                total += collectPubTasks(k, relPath + "/" + k.getName(), out);
            } else if (k.isFile()) {
                long len = k.length();
                out.add(new PubTask(k, relPath, len));
                total += len;
            }
        }
        return total;
    }

    // 是否已开「所有文件访问权限」（Android 11+）：开了之后原生内核可以直接往「下载/pakgate」写文件
    private boolean directAllowed() {
        try {
            if (Build.VERSION.SDK_INT >= 30) {
                return Environment.isExternalStorageManager();
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    // 批量建 MediaStore 条目（IS_PENDING=1），个别机型不支持批量就返回 null
    private Uri[] batchCreate(List<PubTask> tasks) {
        int n = tasks.size();
        Uri[] uris = new Uri[n];
        int batch = 100;
        for (int start = 0; start < n; start += batch) {
            int end = Math.min(n, start + batch);
            ArrayList<ContentProviderOperation> ops = new ArrayList<>();
            for (int i = start; i < end; i++) {
                PubTask t = tasks.get(i);
                ContentValues cv = new ContentValues();
                cv.put(MediaStore.MediaColumns.DISPLAY_NAME, t.file.getName());
                cv.put(MediaStore.MediaColumns.MIME_TYPE, guessMime(t.file.getName()));
                cv.put(MediaStore.MediaColumns.RELATIVE_PATH, t.rel);
                cv.put(MediaStore.MediaColumns.IS_PENDING, 1);
                ops.add(ContentProviderOperation.newInsert(MediaStore.Downloads.EXTERNAL_CONTENT_URI)
                        .withValues(cv).build());
            }
            try {
                ContentProviderResult[] rs = getContentResolver().applyBatch(MediaStore.AUTHORITY, ops);
                if (rs == null || rs.length != ops.size()) throw new IllegalStateException("batch");
                for (int i = 0; i < rs.length; i++) {
                    if (rs[i].uri == null) throw new IllegalStateException("batch uri");
                    uris[start + i] = rs[i].uri;
                }
            } catch (Exception e) {
                for (Uri u : uris) {
                    if (u != null) {
                        try {
                            getContentResolver().delete(u, null, null);
                        } catch (Exception ignored) {
                        }
                    }
                }
                return null;
            }
        }
        return uris;
    }

    // 批量把 IS_PENDING 置 0（失败就逐个 update）
    private void batchFinish(Uri[] uris, boolean[] copied) {
        ArrayList<ContentProviderOperation> ops = new ArrayList<>();
        ArrayList<Uri> list = new ArrayList<>();
        for (int i = 0; i < uris.length; i++) {
            if (uris[i] == null || !copied[i]) continue;
            ContentValues cv = new ContentValues();
            cv.put(MediaStore.MediaColumns.IS_PENDING, 0);
            ops.add(ContentProviderOperation.newUpdate(uris[i]).withValues(cv).build());
            list.add(uris[i]);
        }
        int batch = 100;
        for (int start = 0; start < ops.size(); start += batch) {
            int end = Math.min(ops.size(), start + batch);
            ArrayList<ContentProviderOperation> chunk = new ArrayList<>(ops.subList(start, end));
            try {
                getContentResolver().applyBatch(MediaStore.AUTHORITY, chunk);
            } catch (Exception e) {
                for (int i = start; i < end; i++) {
                    try {
                        ContentValues cv = new ContentValues();
                        cv.put(MediaStore.MediaColumns.IS_PENDING, 0);
                        getContentResolver().update(list.get(i), cv, null, null);
                    } catch (Exception ignored) {
                    }
                }
            }
        }
    }

    // 把缓存文件拷进已建好的 MediaStore 条目
    private boolean copyInto(Uri uri, File f, AtomicLong progress) {
        try (InputStream in = new FileInputStream(f);
             OutputStream out = getContentResolver().openOutputStream(uri)) {
            if (out == null) return false;
            byte[] buf = new byte[1 << 20];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
                if (progress != null) progress.addAndGet(n);
            }
            out.flush();
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    // 把文件清单写进「下载/pakgate/...」：批量创建条目 → 多线程拷内容 → 批量取消 pending
    // 个别机型不支持批量就退回逐个 insert/update
    private int[] publishTasks(List<PubTask> tasks, AtomicLong done) {
        if (tasks.isEmpty()) return new int[]{0, 0};
        int n = tasks.size();
        Uri[] uris = batchCreate(tasks);
        if (uris == null) return publishTasksOneByOne(tasks, done);
        boolean[] copied = new boolean[n];
        int threads = Math.min(6, Math.max(1, n));
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        List<Future<?>> fs = new ArrayList<>();
        for (int i = 0; i < n; i++) {
            final int idx = i;
            fs.add(pool.submit(() -> {
                copied[idx] = copyInto(uris[idx], tasks.get(idx).file, done);
            }));
        }
        pool.shutdown();
        for (Future<?> f : fs) {
            try {
                f.get();
            } catch (Exception ignored) {
            }
        }
        int ok = 0;
        int bad = 0;
        for (int i = 0; i < n; i++) {
            if (copied[i]) {
                ok++;
            } else {
                bad++;
                try {
                    getContentResolver().delete(uris[i], null, null);
                } catch (Exception ignored) {
                }
                uris[i] = null;
            }
        }
        batchFinish(uris, copied);
        return new int[]{ok, bad};
    }

    private int[] publishTasksOneByOne(List<PubTask> tasks, AtomicLong done) {
        int threads = Math.min(3, Math.max(1, tasks.size()));
        ExecutorService pool = Executors.newFixedThreadPool(threads);
        AtomicInteger okN = new AtomicInteger();
        AtomicInteger badN = new AtomicInteger();
        List<Future<?>> fs = new ArrayList<>();
        for (PubTask t : tasks) {
            fs.add(pool.submit(() -> {
                if (publishFile(t.file, t.file.getName(), t.rel, done).isEmpty()) badN.incrementAndGet();
                else okN.incrementAndGet();
            }));
        }
        pool.shutdown();
        for (Future<?> f : fs) {
            try {
                f.get();
            } catch (Exception e) {
                badN.incrementAndGet();
            }
        }
        return new int[]{okN.get(), badN.get()};
    }

    // 把选中的 content:// 还原成 /sdcard 上的真实路径（解到压缩包旁边用）；识别不了返回 null
    private String resolveRealPath(Uri uri) {
        if (uri == null) return null;
        try {
            String auth = uri.getAuthority() == null ? "" : uri.getAuthority();
            if ("com.android.externalstorage.documents".equals(auth)) {
                String docId = android.provider.DocumentsContract.getDocumentId(uri);
                if (docId != null) {
                    int c = docId.indexOf(':');
                    if (c > 0 && "primary".equalsIgnoreCase(docId.substring(0, c))) {
                        File f = new File(Environment.getExternalStorageDirectory(), docId.substring(c + 1));
                        if (f.exists()) return f.getAbsolutePath();
                    }
                }
            }
        } catch (Throwable ignored) {
        }
        Cursor c2 = null;
        try {
            c2 = getContentResolver().query(uri, new String[]{"_data"}, null, null, null);
            if (c2 != null && c2.moveToFirst() && !c2.isNull(0)) {
                String p = c2.getString(0);
                if (p != null && new File(p).exists()) return p;
            }
        } catch (Throwable ignored) {
        } finally {
            if (c2 != null) c2.close();
        }
        return null;
    }

    private String doNativeUnpack(String pkgName, String keyName, String password, boolean beside) throws Exception {
        long tStart = System.currentTimeMillis();
        long tP0 = 0;
        long tP1 = 0;
        String pkgPath = stageInput(pkgName);
        if (pkgPath == null) {
            jobPhase = "idle";
            return "{\"ok\":false,\"error\":" + JSONObject.quote("读不到选中的文件，重新选一下") + "}";
        }
        String keyPath = "";
        if (keyName != null && !keyName.isEmpty()) {
            String kp = stageInput(keyName);
            if (kp == null) {
                jobPhase = "idle";
                return "{\"ok\":false,\"error\":" + JSONObject.quote("读不到钥匙文件，重新选一下") + "}";
            }
            keyPath = kp;
        }
        long tStage = System.currentTimeMillis() - tStart;
        String srcUri = "";
        Uri pkgUri = resolvePicked(pkgName);
        if (pkgUri != null) srcUri = pkgUri.toString();
        // 开了「所有文件访问权限」就直写：默认「下载/pakgate」；勾了「解到压缩包旁边」就写源文件所在目录
        boolean direct = directAllowed();
        boolean directReq = direct;
        String outMode = "cache";
        File outRoot = null;
        if (direct) {
            if (beside) {
                String real = resolveRealPath(pkgUri);
                File parent = real == null ? null : new File(real).getParentFile();
                if (parent != null && parent.isDirectory()) {
                    outRoot = parent;
                    outMode = "beside";
                } else {
                    outMode = "beside_fallback";
                }
            }
            if (outRoot == null) {
                File dl = new File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "pakgate");
                if (dl.exists() || dl.mkdirs()) {
                    outRoot = dl;
                    if (!"beside_fallback".equals(outMode)) outMode = "download";
                } else {
                    direct = false;
                    outRoot = null;
                    outMode = "cache";
                }
            }
        }
        if (outRoot == null) {
            outRoot = new File(getCacheDir(), "out");
            deleteTree(outRoot);
            outMode = "cache";
            if (!outRoot.mkdirs()) {
                jobPhase = "idle";
                return "{\"ok\":false,\"error\":" + JSONObject.quote("缓存目录不可用") + "}";
            }
        }
        jobPhase = "unpack";
        long tU0 = System.currentTimeMillis();
        String raw = MainActivity.nativeUnpack(pkgPath, keyPath, password == null ? "" : password,
                outRoot.getAbsolutePath());
        long tU1 = System.currentTimeMillis();
        JSONObject res = new JSONObject(raw);
        if (!res.optBoolean("ok", false) && direct) {
            // 直写失败（权限或存储异常）就退回缓存 + MediaStore
            direct = false;
            outMode = "cache";
            outRoot = new File(getCacheDir(), "out");
            deleteTree(outRoot);
            if (outRoot.mkdirs()) {
                raw = MainActivity.nativeUnpack(pkgPath, keyPath, password == null ? "" : password,
                        outRoot.getAbsolutePath());
                tU1 = System.currentTimeMillis();
                res = new JSONObject(raw);
            }
        }
        boolean directUsed = direct;
        boolean fallback = directReq && !direct;
        if (!res.optBoolean("ok", false)) {
            jobPhase = "idle";
            if (!direct) deleteTree(outRoot);
            android.util.Log.i("pakgateDiag", "ERR " + raw + " directReq=" + directReq + " direct=" + direct);
            return raw;
        }
        String kind = res.optString("kind", "archive");
        String name = safeName(res.optString("name", "output"));
        String outPath = res.optString("out", "");
        JSONObject done = new JSONObject();
        done.put("ok", true);
        done.put("kind", kind);
        done.put("format", res.optString("format", ""));
        done.put("name", name);
        done.put("files", res.optLong("files", 0));
        done.put("dirs", res.optLong("dirs", 0));
        done.put("size", res.optLong("size", 0));
        done.put("elapsedMs", res.optLong("elapsedMs", 0));
        for (String k : new String[]{"rmUs","coreUs","statUs","stCreateUs","stWriteUs","stSendUs","stFirstUs","stLastUs","stBig","flushWorkers","bigUs","decEndUs","selftestFiles","selftestMb","selftestMs","closeUs","za","workStats"}) {
            if (res.has(k)) done.put(k, res.optLong(k, 0));
        }
        if (direct) {
            done.put("direct", true);
            done.put("savedFiles", res.optLong("files", 0));
            String savedTo;
            if ("beside".equals(outMode)) {
                String base = outRoot.getAbsolutePath();
                String sd = Environment.getExternalStorageDirectory().getAbsolutePath();
                if (base.startsWith(sd)) {
                    base = base.substring(sd.length());
                    while (base.startsWith("/")) base = base.substring(1);
                }
                savedTo = base + "/" + name + ("archive".equals(kind) ? "/" : "");
            } else {
                savedTo = "下载/pakgate/" + name + ("archive".equals(kind) ? "/" : "");
            }
            done.put("savedTo", savedTo);
            deleteTree(new File(getCacheDir(), "in"));
            synchronized (pickLock) {
                staged.clear();
            }
            jobPhase = "idle";
            done.put("directReq", directReq);
            done.put("directUsed", directUsed);
            done.put("fallback", fallback);
            done.put("stageMs", tStage);
            done.put("unpackMs", tU1 - tU0);
            done.put("publishMs", directUsed ? 0L : (tP1 - tP0));
            done.put("outMode", outMode);
            done.put("outDir", outRoot.getAbsolutePath());
            done.put("srcUri", srcUri);
            done.put("writeThreads", res.optInt("writeThreads", 0));
            done.put("totalMs", System.currentTimeMillis() - tStart);
            android.util.Log.i("pakgateDiag", done.toString());
            return done.toString();
        }
        if ("archive".equals(kind)) {
            File dir = new File(outPath);
            String rel = Environment.DIRECTORY_DOWNLOADS + "/pakgate/" + name;
            List<PubTask> tasks = new ArrayList<>();
            long totalBytes = collectPubTasks(dir, rel, tasks);
            pubDone.set(0);
            pubTotal.set(totalBytes);
            jobPhase = "publish";
            tP0 = System.currentTimeMillis();
            int[] stat = publishTasks(tasks, pubDone);
            tP1 = System.currentTimeMillis();
            done.put("savedFiles", stat[0]);
            done.put("savedTo", "下载/pakgate/" + name + "/");
            if (stat[0] == 0 && res.optLong("files", 0) > 0) {
                jobPhase = "idle";
                done.put("ok", false);
                done.put("error", "解压成功，但写入「下载/pakgate」失败（存储空间不够？）");
                deleteTree(outRoot);
                android.util.Log.i("pakgateDiag", done.toString());
                return done.toString();
            }
            if (stat[1] > 0) {
                done.put("warn", "有 " + stat[1] + " 个文件没能保存。");
            }
        } else {
            File file = new File(outPath);
            pubDone.set(0);
            pubTotal.set(file.length());
            jobPhase = "publish";
            tP0 = System.currentTimeMillis();
            String uri = publishFile(file, name, Environment.DIRECTORY_DOWNLOADS + "/pakgate", pubDone);
            tP1 = System.currentTimeMillis();
            if (uri.isEmpty()) {
                jobPhase = "idle";
                done.put("ok", false);
                done.put("error", "解压成功，但写入「下载/pakgate」失败（存储空间不够？）");
                deleteTree(outRoot);
                android.util.Log.i("pakgateDiag", done.toString());
                return done.toString();
            }
            done.put("uri", uri);
            done.put("savedTo", "下载/pakgate/" + name);
        }
        // 成功：清掉临时输入和输出，释放缓存空间
        deleteTree(outRoot);
        File inDir = new File(getCacheDir(), "in");
        deleteTree(inDir);
        synchronized (pickLock) {
            staged.clear();
        }
        jobPhase = "idle";
        done.put("directReq", directReq);
        done.put("directUsed", directUsed);
        done.put("fallback", fallback);
        done.put("stageMs", tStage);
        done.put("unpackMs", tU1 - tU0);
        done.put("publishMs", directUsed ? 0L : (tP1 - tP0));
        done.put("outMode", outMode);
        done.put("outDir", outRoot == null ? "" : outRoot.getAbsolutePath());
        done.put("srcUri", srcUri);
        done.put("writeThreads", res.optInt("writeThreads", 0));
        done.put("totalMs", System.currentTimeMillis() - tStart);
        android.util.Log.i("pakgateDiag", done.toString());
        return done.toString();
    }

    // 把 assets 里的自解压门模板拷到缓存（打包「不加锁」单文件门用）
    private String ensureOpenerTemplate() {
        File dir = new File(getCacheDir(), "opener");
        File dst = new File(dir, "pakgate-opener.exe");
        if (dst.exists() && dst.length() > 0) return dst.getAbsolutePath();
        if (!dir.exists() && !dir.mkdirs()) return null;
        try (InputStream in = getAssets().open("pakgate-opener.exe");
             OutputStream out = new FileOutputStream(dst)) {
            byte[] buf = new byte[1 << 20];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
            out.flush();
        } catch (Exception e) {
            dst.delete();
            return null;
        }
        return dst.length() > 0 ? dst.getAbsolutePath() : null;
    }

    // 原生打包：缓存里选中的树 -> 加锁输出 .engine+.neg / 不加锁输出单文件自解压门 .exe -> 发布到「下载/pakgate」
    private String doNativePack(String rootName, String password, boolean lock) throws Exception {
        if (packTree == null) {
            jobPhase = "idle";
            return "{\"ok\":false,\"error\":" + JSONObject.quote("请重新选择文件夹") + "}";
        }
        String src = stageTree(packTree, rootName);
        if (src == null) {
            jobPhase = "idle";
            return "{\"ok\":false,\"error\":" + JSONObject.quote("读不到选中的文件夹，重新选一下") + "}";
        }
        File outDir = new File(getCacheDir(), "packout");
        deleteTree(outDir);
        if (!outDir.mkdirs() && !outDir.isDirectory()) {
            jobPhase = "idle";
            deleteTree(new File(getCacheDir(), "inpack"));
            return "{\"ok\":false,\"error\":" + JSONObject.quote("缓存目录不可用") + "}";
        }
        String base = safeName(rootName);
        File engine;
        File key = null;
        boolean sfx;
        String opener = "";
        if (lock) {
            engine = new File(outDir, base + ".engine");
            key = new File(outDir, base + ".neg");
            sfx = false;
        } else {
            engine = new File(outDir, base + ".exe");
            sfx = true;
            opener = ensureOpenerTemplate();
            if (opener == null) {
                jobPhase = "idle";
                deleteTree(new File(getCacheDir(), "inpack"));
                deleteTree(outDir);
                return "{\"ok\":false,\"error\":" + JSONObject.quote("缺少自解压模板") + "}";
            }
        }
        jobPhase = "pack";
        String raw = MainActivity.nativePack(src, engine.getAbsolutePath(),
                lock ? key.getAbsolutePath() : "", password == null ? "" : password,
                sfx, opener);
        JSONObject res = new JSONObject(raw);
        if (!res.optBoolean("ok", false)) {
            jobPhase = "idle";
            deleteTree(new File(getCacheDir(), "inpack"));
            deleteTree(outDir);
            return raw;
        }
        pubDone.set(0);
        pubTotal.set(lock ? engine.length() + key.length() : engine.length());
        jobPhase = "publish";
        String u1 = publishFile(engine, base + (lock ? ".engine" : ".exe"),
                Environment.DIRECTORY_DOWNLOADS + "/pakgate", pubDone);
        boolean pubOk = !u1.isEmpty();
        if (lock) {
            String u2 = publishFile(key, base + ".neg",
                    Environment.DIRECTORY_DOWNLOADS + "/pakgate", pubDone);
            pubOk = pubOk && !u2.isEmpty();
        }
        if (!pubOk) {
            jobPhase = "idle";
            deleteTree(new File(getCacheDir(), "inpack"));
            deleteTree(outDir);
            return "{\"ok\":false,\"error\":" + JSONObject.quote("打包成功，但写入「下载/pakgate」失败（存储空间不够？）") + "}";
        }
        long engineSize = engine.length();
        long keySize = lock ? key.length() : 0;
        deleteTree(new File(getCacheDir(), "inpack"));
        deleteTree(outDir);
        jobPhase = "idle";
        JSONObject done = new JSONObject();
        done.put("ok", true);
        done.put("locked", lock);
        done.put("engineName", base + (lock ? ".engine" : ".exe"));
        done.put("keyName", lock ? base + ".neg" : "");
        done.put("engineSize", engineSize);
        done.put("keySize", keySize);
        done.put("files", res.optLong("files", 0));
        done.put("dirs", res.optLong("dirs", 0));
        done.put("elapsedMs", res.optLong("elapsedMs", 0));
        done.put("savedTo", "下载/pakgate/");
        return done.toString();
    }

    private void deliverNativeResult(final String json) {
        synchronized (resultLock) {
            pendingResult = json;
        }
        runOnUiThread(() -> {
            if (web != null) {
                web.evaluateJavascript(
                        "window.__pgNativeResult && window.__pgNativeResult(" +
                                JSONObject.quote(json) + ")", null);
            }
        });
    }

    // 把选中的文件夹整个列出来（含空目录），交给页面去打包
    private String listTree(Uri tree) {
        JSONObject out = new JSONObject();
        try {
            String name = "pakgate";
            Cursor c = getContentResolver().query(tree,
                    new String[]{DocumentsContract.Document.COLUMN_DISPLAY_NAME}, null, null, null);
            if (c != null) {
                try {
                    if (c.moveToFirst() && !c.isNull(0)) name = c.getString(0);
                } finally {
                    c.close();
                }
            }
            JSONArray files = new JSONArray();
            walkTree(tree, DocumentsContract.getTreeDocumentId(tree), "", files, 0);
            out.put("name", name);
            out.put("files", files);
        } catch (Exception e) {
            try {
                out.put("error", e.toString());
            } catch (Exception ignored) {
            }
        }
        return out.toString();
    }

    private void walkTree(Uri tree, String docId, String prefix, JSONArray out, int depth)
            throws Exception {
        if (depth > 32) return;
        Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId);
        String[] cols = {
                DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE,
                DocumentsContract.Document.COLUMN_SIZE,
        };
        Cursor c = getContentResolver().query(children, cols, null, null, null);
        if (c == null) return;
        try {
            while (c.moveToNext()) {
                String id = c.getString(0);
                String name = c.getString(1);
                String mime = c.getString(2);
                long size = c.isNull(3) ? -1 : c.getLong(3);
                String path = prefix.isEmpty() ? name : prefix + "/" + name;
                if (DocumentsContract.Document.MIME_TYPE_DIR.equals(mime)) {
                    JSONObject d = new JSONObject();
                    d.put("path", path);
                    d.put("dir", true);
                    d.put("size", 0);
                    out.put(d);
                    walkTree(tree, id, path, out, depth + 1);
                } else if (size >= 0) {
                    JSONObject f = new JSONObject();
                    f.put("path", path);
                    f.put("dir", false);
                    f.put("size", size);
                    f.put("uri", DocumentsContract.buildDocumentUriUsingTree(tree, id).toString());
                    out.put(f);
                }
                if (out.length() > 50000) return;
            }
        } finally {
            c.close();
        }
    }

    // 把选中的树整个拷进 cacheDir/inpack/<rootName>/（原生打包内核只认本地文件路径）
    private String stageTree(Uri tree, String rootName) {
        File base = new File(getCacheDir(), "inpack");
        deleteTree(base);
        File dest = new File(base, safeName(rootName));
        if (!dest.mkdirs() && !dest.isDirectory()) {
            jobPhase = "idle";
            return null;
        }
        jobPhase = "stage";
        stageDone = 0;
        stageTotal = 0;
        try {
            stageTotal = treeBytes(tree, DocumentsContract.getTreeDocumentId(tree));
        } catch (Exception ignored) {
        }
        if (!walkStage(tree, DocumentsContract.getTreeDocumentId(tree), dest, 0)) {
            jobPhase = "idle";
            return null;
        }
        return dest.getAbsolutePath();
    }

    // 先遍历一次算出全部文件字节数（给进度条用）
    private long treeBytes(Uri tree, String docId) {
        long total = 0;
        Cursor c = null;
        try {
            Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId);
            c = getContentResolver().query(children, new String[]{
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                    DocumentsContract.Document.COLUMN_MIME_TYPE,
                    DocumentsContract.Document.COLUMN_SIZE}, null, null, null);
            if (c == null) return 0;
            while (c.moveToNext()) {
                String id = c.getString(0);
                String mime = c.getString(1);
                long size = c.isNull(2) ? 0 : c.getLong(2);
                if (DocumentsContract.Document.MIME_TYPE_DIR.equals(mime)) {
                    total += treeBytes(tree, id);
                } else {
                    total += size;
                }
            }
        } catch (Exception ignored) {
        } finally {
            if (c != null) c.close();
        }
        return total;
    }

    // 递归拷树：目录 -> mkdirs（空目录也保留）；文件 -> 拷内容，名字过 safeName
    private boolean walkStage(Uri tree, String docId, File dir, int depth) {
        if (depth > 32) return true;
        Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId);
        String[] cols = {
                DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE,
        };
        Cursor c = null;
        try {
            c = getContentResolver().query(children, cols, null, null, null);
            if (c == null) return true;
            while (c.moveToNext()) {
                String id = c.getString(0);
                String name = c.getString(1);
                String mime = c.getString(2);
                if (DocumentsContract.Document.MIME_TYPE_DIR.equals(mime)) {
                    File sub = new File(dir, safeName(name));
                    if (!sub.exists() && !sub.mkdirs()) return false;
                    if (!walkStage(tree, id, sub, depth + 1)) return false;
                } else {
                    File dst = new File(dir, safeName(name));
                    File tmp = new File(dir, safeName(name) + ".part");
                    Uri srcUri = DocumentsContract.buildDocumentUriUsingTree(tree, id);
                    try (InputStream in = getContentResolver().openInputStream(srcUri);
                         OutputStream out = new FileOutputStream(tmp)) {
                        if (in == null) return false;
                        byte[] buf = new byte[1 << 20];
                        int n;
                        while ((n = in.read(buf)) > 0) {
                            out.write(buf, 0, n);
                            stageDone += n;
                        }
                        out.flush();
                    } catch (Exception e) {
                        tmp.delete();
                        return false;
                    }
                    if (dst.exists()) dst.delete();
                    if (!tmp.renameTo(dst)) {
                        tmp.delete();
                        return false;
                    }
                }
            }
            return true;
        } catch (Exception e) {
            return false;
        } finally {
            if (c != null) c.close();
        }
    }

    // 从系统设置返回时通知页面刷新「极速直写」状态
    @Override
    protected void onResume() {
        super.onResume();
        if (web != null) {
            web.evaluateJavascript("window.__pgDirectChanged && window.__pgDirectChanged()", null);
        }
    }

    @Override
    public void onBackPressed() {
        finish();
    }

    @Override
    protected void onDestroy() {
        for (SaveJob job : jobs.values()) {
            try {
                job.out.close();
            } catch (Exception ignored) {
            }
        }
        jobs.clear();
        for (InputStream in : readers.values()) {
            try {
                in.close();
            } catch (Exception ignored) {
            }
        }
        readers.clear();
        if (web != null) {
            ViewGroup parent = (ViewGroup) web.getParent();
            if (parent != null) parent.removeView(web);
            web.destroy();
            web = null;
        }
        super.onDestroy();
    }

    // 页面里的 window.PGAndroid
    private class Bridge {
        @JavascriptInterface
        public String version() {
            return "1";
        }

        // 页面靠这个决定要不要显示「打包」页：只有完整版（包名带 .full）才给打包
        @JavascriptInterface
        public String features() {
            String base = "com.pakgate.full".equals(getPackageName()) ? "unpack,pack" : "unpack";
            return nativeOk ? base + ",native" : base;
        }

        @JavascriptInterface
        public String nativeVersion() {
            if (!nativeOk) return "";
            try {
                return MainActivity.nativeVersion();
            } catch (Throwable t) {
                return "";
            }
        }

        // 是否已开「所有文件访问权限」（开了之后解压直接写进「下载/pakgate」，不用逐个文件写入）
        @JavascriptInterface
        public boolean directReady() {
            return directAllowed();
        }

        // 打开系统的「所有文件访问权限」设置页
        @JavascriptInterface
        public void requestDirect() {
            runOnUiThread(() -> {
                try {
                    Intent i;
                    if (Build.VERSION.SDK_INT >= 30) {
                        i = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                                Uri.parse("package:" + getPackageName()));
                    } else {
                        i = new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                                Uri.parse("package:" + getPackageName()));
                    }
                    startActivity(i);
                } catch (Exception e) {
                    try {
                        startActivity(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION));
                    } catch (Exception ignored) {
                        Toast.makeText(MainActivity.this, "打不开系统设置", Toast.LENGTH_SHORT).show();
                    }
                }
            });
        }

        // 原生库没加载上时把原因给页面看（否则会悄悄退回网页版内核，用户不知道）
        @JavascriptInterface
        public String nativeError() {
            return nativeOk ? "" : nativeLoadError;
        }

        // 进度格式：phase,done,total（phase：stage 拷进缓存 / unpack 原生解压 / publish 写入下载目录）
        @JavascriptInterface
        public String nativeProgress() {
            String ph = jobPhase;
            if ("stage".equals(ph)) {
                return "stage," + stageDone + "," + stageTotal;
            }
            if ("publish".equals(ph)) {
                return "publish," + pubDone.get() + "," + pubTotal.get();
            }
            if ("pack".equals(ph)) {
                String p = "0,0";
                if (nativeOk) {
                    try {
                        p = MainActivity.nativeProgress();
                    } catch (Throwable t) {
                        p = "0,0";
                    }
                }
                return "pack," + p;
            }
            if ("unpack".equals(ph)) {
                String p = "0,0";
                if (nativeOk) {
                    try {
                        p = MainActivity.nativeProgress();
                    } catch (Throwable t) {
                        p = "0,0";
                    }
                }
                return "unpack," + p;
            }
            return "idle,0,0";
        }

        // JS 同步调用：把选中的文件拷进缓存并识别格式（通用压缩包走这里兜底）
        @JavascriptInterface
        public String nativeInspect(String pkgName, String keyName) {
            if (!nativeOk) return "{\"ok\":false,\"error\":\"原生内核没有加载\"}";
            try {
                String pkg = stageInput(pkgName);
                if (pkg == null) return "{\"ok\":false,\"error\":\"读不到选中的文件\"}";
                String key = "";
                if (keyName != null && !keyName.isEmpty()) {
                    String k = stageInput(keyName);
                    if (k != null) key = k;
                }
                return MainActivity.nativeInspect(pkg, key);
            } catch (Throwable t) {
                return "{\"ok\":false,\"error\":" + JSONObject.quote("识别失败：" + t) + "}";
            } finally {
                jobPhase = "idle";
            }
        }

        // 页面轮询兜底取最终结果：取一次就清空，没结果时返回空串
        @JavascriptInterface
        public String nativeResult() {
            synchronized (resultLock) {
                String r = pendingResult;
                pendingResult = "";
                return r;
            }
        }

        // JS 发起解包：立刻返回，后台线程跑，完成后回调 window.__pgNativeResult(json)
        @JavascriptInterface
        public void nativeUnpack(final String pkgName, final String keyName, final String password, final boolean beside) {
            synchronized (resultLock) {
                pendingResult = "";
            }
            if (!nativeOk) {
                deliverNativeResult("{\"ok\":false,\"error\":\"原生内核没有加载\"}");
                return;
            }
            new Thread(() -> {
                String json;
                try {
                    json = doNativeUnpack(pkgName, keyName, password, beside);
                } catch (Throwable t) {
                    jobPhase = "idle";
                    json = "{\"ok\":false,\"error\":" + JSONObject.quote("解包出错：" + t) + "}";
                }
                deliverNativeResult(json);
            }).start();
        }

        // JS 发起打包：立刻返回，后台线程跑，完成后回调 window.__pgNativeResult(json)
        @JavascriptInterface
        public void nativePack(final String rootName, final String password, final boolean lock) {
            synchronized (resultLock) {
                pendingResult = "";
            }
            if (!nativeOk) {
                deliverNativeResult("{\"ok\":false,\"error\":\"原生内核没有加载\"}");
                return;
            }
            new Thread(() -> {
                String json;
                try {
                    json = doNativePack(rootName, password, lock);
                } catch (Throwable t) {
                    jobPhase = "idle";
                    json = "{\"ok\":false,\"error\":" + JSONObject.quote("打包出错：" + t) + "}";
                }
                deliverNativeResult(json);
            }).start();
        }

        @JavascriptInterface
        public void pickFolder() {
            // 打包只有完整版（包名带 .full）能用；只解包版页面已经藏了入口，这里再兜一层
            if (!"com.pakgate.full".equals(getPackageName())) {
                runOnUiThread(() -> {
                    Toast.makeText(MainActivity.this, "这是只解包版，不能打包", Toast.LENGTH_SHORT).show();
                    if (web != null) {
                        web.evaluateJavascript(
                                "window.__pgFolderResult && window.__pgFolderResult('{\"error\":\"这是只解包版，不能打包\"}')",
                                null);
                    }
                });
                return;
            }
            runOnUiThread(() -> {
                Intent i = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
                i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
                try {
                    startActivityForResult(i, REQ_TREE);
                } catch (Exception e) {
                    Toast.makeText(MainActivity.this, "打不开文件夹选择器", Toast.LENGTH_SHORT).show();
                }
            });
        }

        @JavascriptInterface
        public String openRead(String uri) {
            try {
                InputStream in = getContentResolver().openInputStream(Uri.parse(uri));
                if (in == null) return "";
                String token = "r" + (++readerSeq);
                readers.put(token, in);
                return token;
            } catch (Exception e) {
                return "";
            }
        }

        @JavascriptInterface
        public String readChunk(String token, int len) {
            InputStream in = readers.get(token);
            if (in == null) return "";
            try {
                byte[] buf = new byte[len];
                int got = 0;
                while (got < len) {
                    int n = in.read(buf, got, len - got);
                    if (n <= 0) break;
                    got += n;
                }
                if (got <= 0) return "";
                return Base64.encodeToString(
                        got == len ? buf : Arrays.copyOf(buf, got), Base64.NO_WRAP);
            } catch (Exception e) {
                return "";
            }
        }

        @JavascriptInterface
        public void closeRead(String token) {
            InputStream in = readers.remove(token);
            if (in != null) {
                try {
                    in.close();
                } catch (Exception ignored) {
                }
            }
        }

        @JavascriptInterface
        public String saveStart(String name, String mime) {
            try {
                ContentValues cv = new ContentValues();
                cv.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
                cv.put(MediaStore.MediaColumns.MIME_TYPE, mime);
                cv.put(MediaStore.MediaColumns.RELATIVE_PATH,
                        Environment.DIRECTORY_DOWNLOADS + "/pakgate");
                cv.put(MediaStore.MediaColumns.IS_PENDING, 1);
                Uri uri = getContentResolver().insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, cv);
                if (uri == null) return "";
                OutputStream out = getContentResolver().openOutputStream(uri);
                if (out == null) {
                    getContentResolver().delete(uri, null, null);
                    return "";
                }
                SaveJob job = new SaveJob();
                job.uri = uri;
                job.out = out;
                String token = "job" + (++seq);
                jobs.put(token, job);
                return token;
            } catch (Exception e) {
                return "";
            }
        }

        @JavascriptInterface
        public boolean saveChunk(String token, String b64) {
            SaveJob job = jobs.get(token);
            if (job == null) return false;
            try {
                job.out.write(Base64.decode(b64, Base64.DEFAULT));
                return true;
            } catch (Exception e) {
                return false;
            }
        }

        @JavascriptInterface
        public String saveEnd(String token) {
            SaveJob job = jobs.remove(token);
            if (job == null) return "";
            try {
                job.out.flush();
                job.out.close();
                ContentValues cv = new ContentValues();
                cv.put(MediaStore.MediaColumns.IS_PENDING, 0);
                getContentResolver().update(job.uri, cv, null, null);
                return job.uri.toString();
            } catch (Exception e) {
                try {
                    getContentResolver().delete(job.uri, null, null);
                } catch (Exception ignored) {
                }
                return "";
            }
        }

        @JavascriptInterface
        public void saveAbort(String token) {
            SaveJob job = jobs.remove(token);
            if (job == null) return;
            try {
                job.out.close();
            } catch (Exception ignored) {
            }
            try {
                getContentResolver().delete(job.uri, null, null);
            } catch (Exception ignored) {
            }
        }

        @JavascriptInterface
        public void open(String uri) {
            runOnUiThread(() -> {
                try {
                    Intent i = new Intent(Intent.ACTION_VIEW);
                    i.setDataAndType(Uri.parse(uri), "*/*");
                    i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
                    startActivity(Intent.createChooser(i, "打开"));
                } catch (Exception e) {
                    Toast.makeText(MainActivity.this,
                            "没有能打开它的应用，去「下载/pakgate」里找", Toast.LENGTH_LONG).show();
                }
            });
        }

        @JavascriptInterface
        public void toast(String msg) {
            runOnUiThread(() -> Toast.makeText(MainActivity.this, msg, Toast.LENGTH_SHORT).show());
        }
    }
}
