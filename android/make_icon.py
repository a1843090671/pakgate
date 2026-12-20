# 从仓库的 assets/icon.png 生成安卓各密度图标（和电脑端用同一套图标）
import os
from PIL import Image

root = os.path.dirname(os.path.abspath(__file__))
src = os.path.join(root, "..", "assets", "icon.png")
res = os.path.join(root, "res")

img = Image.open(src).convert("RGBA")

sizes = {"mipmap-mdpi": 48, "mipmap-hdpi": 72, "mipmap-xhdpi": 96,
         "mipmap-xxhdpi": 144, "mipmap-xxxhdpi": 192}
for folder, size in sizes.items():
    out_dir = os.path.join(res, folder)
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, "ic_launcher.png")
    img.resize((size, size), Image.LANCZOS).save(out)
    print("wrote", out, size)
