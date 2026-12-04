package dev.exact.canvas

import android.graphics.Bitmap

/** Small paths kept as pictures ([Player.icon]): a symbol's fill or stroke, the same in every row, drawn from a bitmap
 * as Android draws a vector drawable. On PowerVR HWUI has no GPU path for them: each was stroked and filled into a mask
 * on RenderThread and its workers, for every row that came (easy on a Pixel 10 Pro XL at 12k dp/s: 30 ms/s of hwuiTask
 * the Views app does not have). On Mali the first frame's path atlas compiles the driver's shaders (~8 ms on a
 * Pixel 9a). icons=0|1 to compare. */
internal object Icons {
    @JvmField var on = true
    const val MAX = 160
    const val CAP = 256
    data class Key(val a: Long, val b: Long, val n: Int)
    class Entry(val bmp: Bitmap, val dx: Float, val dy: Float)
    val map = java.util.concurrent.ConcurrentHashMap<Key, Entry>()
}

/**
 * Whether a stroked polyline is drawn as lines and discs ([Player.strokePolyline]): where HWUI rasterizes paths on the
 * CPU (PowerVR's Vulkan: no multisampled path rendering). Elsewhere it stays a path, which the GPU strokes for less
 * CPU than the lines take (Mali, crypto's fling: lines 22 MB less and 10% more CPU). poly=1|0 to compare.
 */
internal object Polylines {
    @JvmField var mesh = true
    @JvmField var on = try {
        Class.forName("android.os.SystemProperties").getMethod("get", String::class.java).invoke(null, "ro.hardware.vulkan") == "powervr"
    } catch (e: Exception) { false }
}

/** Picture [id] (announced by IMAGE_DEF, [w]×[h]) as a bitmap: with [hwbuf], straight into a GPU buffer wrapped as a
 * hardware bitmap (as an image loader's decode-to-hardware bitmap is: no heap copy, no upload on the RenderThread). */
internal fun makePicture(id: Int, w: Int, h: Int, hwbuf: Boolean): Bitmap {
    if (hwbuf) {
        // The picture was decoded into a GPU buffer: wrap that one (no copy at all).
        val own = try { Native.imageBuffer(id) } catch (e: UnsatisfiedLinkError) { null }
        if (own != null) {
            val bmp = Bitmap.wrapHardwareBuffer(own, android.graphics.ColorSpace.get(android.graphics.ColorSpace.Named.SRGB))
            own.close()
            if (bmp != null) return bmp
        }
        val hb = android.hardware.HardwareBuffer.create(w, h, android.hardware.HardwareBuffer.RGBA_8888, 1,
            android.hardware.HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or android.hardware.HardwareBuffer.USAGE_CPU_WRITE_OFTEN)
        val ok = try { Native.copyImageToBuffer(id, hb) } catch (e: UnsatisfiedLinkError) { false }
        val bmp = if (ok) Bitmap.wrapHardwareBuffer(hb, android.graphics.ColorSpace.get(android.graphics.ColorSpace.Named.SRGB)) else null
        hb.close()
        if (bmp != null) return bmp
    }
    val bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
    Native.copyImage(id, bmp)
    bmp.prepareToDraw()
    return bmp
}

/** A layer's one path as [Player] read it (at word [at] of the layer's ops), so a dash phase recorded again each frame
 * neither reads nor measures it again. */
internal class PathMemo {
    val path = android.graphics.Path()
    val measure = android.graphics.PathMeasure()
    var at = -1
    var end = 0
    var moves = 0
    var closes = false
    var length = -1f
}
