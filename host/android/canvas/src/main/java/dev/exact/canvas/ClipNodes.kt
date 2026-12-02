package dev.exact.canvas

import android.graphics.Canvas
import android.graphics.Matrix
import android.graphics.Outline
import android.graphics.RectF
import android.graphics.RenderNode

/**
 * Stack of [RenderNode] outline clips for integer-aligned circular rounded-rectangle
 * clips (opcode 4).
 *
 * On OpenGL ES HWUI drivers (such as PowerVR GE8320 on Android 11), `Canvas.clipPath`
 * with a rounded-rect path causes Skia to rasterize a per-child software path mask
 * for every moving draw inside the clip. Clipping via `RenderNode.setOutline` +
 * `setClipToOutline(true)` gives HWUI an explicit hardware RRect outline with zero
 * per-child software path masks. Each clip allocates a fresh [RenderNode] so retained
 * display lists (rows, layers, slots, backdrops) never alias a re-recorded node.
 */
internal class ClipNodes {
    internal class Open(
        val depth: Int,
        val node: RenderNode,
        val outer: Canvas,
        val outerShiftX: Float,
        val outerShiftY: Float,
        val parentPlacements: ArrayList<PaintedOrigins.Placement>?,
    )

    private val stack = ArrayList<Open>(4)
    private val outline = Outline()
    private val vals = FloatArray(9)
    private val nextMatrix = Matrix()

    var activeCanvas: Canvas? = null
        private set
    var activeNode: RenderNode? = null
        private set
    var activeShiftX = 0f
        private set
    var activeShiftY = 0f
        private set

    fun depth(): Int = stack.size

    fun topClipBase(): Int = if (stack.isEmpty()) 0 else stack[stack.size - 1].depth

    fun isTop(matrixDepth: Int): Boolean =
        stack.isNotEmpty() && stack[stack.size - 1].depth == matrixDepth

    fun activeMatrix(): Matrix = nextMatrix

    fun tryPush(
        outer: Canvas,
        current: Matrix,
        rect: RectF,
        radius: Float,
        shiftX: Float,
        shiftY: Float,
        matrixDepth: Int,
        parentPlacements: ArrayList<PaintedOrigins.Placement>?,
    ): Boolean {
        if (!outer.isHardwareAccelerated) return false
        current.getValues(vals)
        val sx = vals[0]; val ky = vals[3]
        val kx = vals[1]; val sy = vals[4]
        if (kx != 0f || ky != 0f || vals[6] != 0f || vals[7] != 0f || vals[8] != 1f || sx <= 0f || sy <= 0f) {
            return false
        }
        if (Math.abs(sx - sy) > 1e-3f) return false
        val fl = rect.left * sx + vals[2]
        val ft = rect.top * sy + vals[5]
        val fr = rect.right * sx + vals[2]
        val fb = rect.bottom * sy + vals[5]
        val l = Math.round(fl)
        val t = Math.round(ft)
        val r = Math.round(fr)
        val b = Math.round(fb)
        if (r <= l || b <= t) return false
        // Preserve subpixel clip edges by falling back to Canvas.clipPath when bounds are fractional.
        if (Math.abs(fl - l) > 0.02f || Math.abs(ft - t) > 0.02f || Math.abs(fr - r) > 0.02f || Math.abs(fb - b) > 0.02f) {
            return false
        }
        val node = RenderNode("exact clip")
        val w = r - l
        val h = b - t
        node.setPosition(l, t, r, b)
        outline.setRoundRect(0, 0, w, h, radius * sx)
        node.setOutline(outline)
        node.setClipToOutline(true)
        val inner = node.beginRecording(w, h)
        nextMatrix.set(current)
        nextMatrix.postTranslate(-l.toFloat(), -t.toFloat())
        stack.add(Open(matrixDepth, node, outer, shiftX, shiftY, parentPlacements))
        activeCanvas = inner
        activeNode = node
        activeShiftX = shiftX + l.toFloat()
        activeShiftY = shiftY + t.toFloat()
        return true
    }

    fun pop(identity: Matrix): Open {
        val top = stack.removeAt(stack.size - 1)
        top.node.endRecording()
        top.outer.save()
        top.outer.setMatrix(identity)
        top.outer.drawRenderNode(top.node)
        top.outer.restore()
        return top
    }

    fun abortTo(base: Int) {
        while (stack.size > base) {
            stack.removeAt(stack.size - 1).node.endRecording()
        }
    }
}
