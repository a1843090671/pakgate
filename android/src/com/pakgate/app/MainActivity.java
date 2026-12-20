// 打包酱安卓壳：把网页版装进 WebView，离线可用，解包结果存到「下载/pakgate」。
// 只用系统 API，不依赖 AndroidX，也不申请任何权限（页面从本地资源加载，不联网）。
package com.pakgate.app;

import android.app.Activity;
import android.content.ContentValues;
import android.content.Intent;
import android.database.Cursor;
import android.graphics.Color;
import android.net.Uri;
import android.os.Bundle;
import android.os.Environment;
import android.provider.DocumentsContract;
import android.provider.MediaStore;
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
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.Arrays;
import java.util.HashMap;
import java.util.Map;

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
        if (fileCallback != null) {
            fileCallback.onReceiveValue(result);
            fileCallback = null;
        }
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
            return "com.pakgate.full".equals(getPackageName()) ? "unpack,pack" : "unpack";
        }

        @JavascriptInterface
        public void pickFolder() {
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
