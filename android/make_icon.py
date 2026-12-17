import os
from PIL import Image, ImageDraw, ImageFont

root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "res")
base_size = 1024
img = Image.new("RGBA", (base_size, base_size), (0, 0, 0, 0))
d = ImageDraw.Draw(img)

# 圆角方块 + 上下渐变（和网页 logo 同色系）
top = (53, 121, 90)
bottom = (32, 74, 55)
rect = Image.new("RGBA", (base_size, base_size), (0, 0, 0, 0))
rd = ImageDraw.Draw(rect)
for y in range(base_size):
    t = y / (base_size - 1)
    color = tuple(int(top[i] + (bottom[i] - top[i]) * t) for i in range(3)) + (255,)
    rd.line([(0, y), (base_size, y)], fill=color)
mask = Image.new("L", (base_size, base_size), 0)
ImageDraw.Draw(mask).rounded_rectangle([0, 0, base_size - 1, base_size - 1], radius=210, fill=255)
img.paste(rect, (0, 0), mask)

# 画一个「门」：用字形，找不到字体就退化成几何图形
glyph = "门"
font = None
for path in [
    r"C:\Windows\Fonts\msyhbd.ttc",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\simhei.ttf",
]:
    if os.path.exists(path):
        try:
            font = ImageFont.truetype(path, 560)
            break
        except Exception:
            font = None

if font is not None:
    text = glyph
    bbox = d.textbbox((0, 0), text, font=font)
    w = bbox[2] - bbox[0]
    h = bbox[3] - bbox[1]
    d.text(
        ((base_size - w) / 2 - bbox[0], (base_size - h) / 2 - bbox[1] - 20),
        text,
        font=font,
        fill=(246, 243, 238, 255),
    )
else:
    # 退化图形：门框 + 门把手
    d.rounded_rectangle([300, 230, 724, 800], radius=28, outline=(246, 243, 238, 255), width=52)
    d.ellipse([600, 520, 660, 580], fill=(246, 243, 238, 255))

sizes = {"mipmap-mdpi": 48, "mipmap-hdpi": 72, "mipmap-xhdpi": 96,
         "mipmap-xxhdpi": 144, "mipmap-xxxhdpi": 192}
for folder, size in sizes.items():
    out_dir = os.path.join(root, folder)
    os.makedirs(out_dir, exist_ok=True)
    img.resize((size, size), Image.LANCZOS).save(os.path.join(out_dir, "ic_launcher.png"))
    print("wrote", os.path.join(folder, "ic_launcher.png"), size)
