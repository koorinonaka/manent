using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
public static class F41c {
  [DllImport("user32.dll")] static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
  [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr desktop);
  public static bool InputDesktop() {
    var desktop = OpenInputDesktop(0, false, 1);
    return desktop != IntPtr.Zero && CloseDesktop(desktop);
  }
  public static string PixelSignature(string path) {
    using (var image = new Bitmap(path))
    using (var digest = SHA256.Create()) {
      var bytes = new StringBuilder();
      int count = image.GetFrameCount(FrameDimension.Time);
      for (int i = 0; i < count; i++) {
        image.SelectActiveFrame(FrameDimension.Time, i);
        for (int y = 1; y < image.Height; y += 5)
          for (int x = 1; x < image.Width; x += 5) {
            var color = image.GetPixel(x, y);
            bytes.Append(color.R >= 128 ? '1' : '0');
            bytes.Append(color.G >= 128 ? '1' : '0');
            bytes.Append(color.B >= 128 ? '1' : '0');
          }
      }
      return String.Format("{0}x{1}/{2} frames/{3}", image.Width, image.Height, count,
        BitConverter.ToString(digest.ComputeHash(Encoding.ASCII.GetBytes(bytes.ToString()))).Replace("-", ""));
    }
  }
}
