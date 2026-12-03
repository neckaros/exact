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
 * Clipping via `RenderNode.setOutline` + `setClipToOutline(true)` expresses the
 * clip as a node outline rather than `Canvas.clipPath`. Each clip allocates a
 * fresh [RenderNode] so retained display lists (rows, layers, slots, backdrops)
 * never alias a re-recorded node.
 */
internal class ClipNodes {
    internal class Open(
        val depth: Int,
        val node: RenderNode,
        val outer: Canvas,
        val outerShiftX: Float,
        val outerShiftY: Float,
        var parentPlacements: ArrayList<PaintedOrigins.Placement>?,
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

    fun setParentPlacements(p: ArrayList<PaintedOrigins.Placement>?) {
        stack[stack.size - 1].parentPlacements = p
    }

    fun tryPush(
        outer: Canvas,
        current: Matrix,
        rect: RectF,
        rx: Float,
        ry: Float,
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
        if (sx != sy) return false
        val radX = rx.toDouble() * sx
        val radY = ry.toDouble() * sy
        if (radX <= 0.0 || Math.abs(radX - radY) > 0.01) return false
        if (Math.abs(shiftX) > MAX_CLIP_COORD || Math.abs(shiftY) > MAX_CLIP_COORD) return false
        if (Math.abs(vals[2]) > MAX_CLIP_COORD || Math.abs(vals[5]) > MAX_CLIP_COORD) return false
        val fl = rect.left.toDouble() * sx + vals[2]
        val ft = rect.top.toDouble() * sy + vals[5]
        val fr = rect.right.toDouble() * sx + vals[2]
        val fb = rect.bottom.toDouble() * sy + vals[5]
        val lL = Math.round(fl)
        val tL = Math.round(ft)
        val rL = Math.round(fr)
        val bL = Math.round(fb)
        val wL = rL - lL
        val hL = bL - tL
        if (wL <= 0L || hL <= 0L || wL > MAX_CLIP_DIM || hL > MAX_CLIP_DIM) return false
        if (lL < -MAX_CLIP_COORD || lL > MAX_CLIP_COORD || tL < -MAX_CLIP_COORD || tL > MAX_CLIP_COORD) return false
        // Preserve subpixel clip edges by falling back to Canvas.clipPath when bounds are fractional.
        if (Math.abs(fl - lL) > 0.02 || Math.abs(ft - tL) > 0.02 || Math.abs(fr - rL) > 0.02 || Math.abs(fb - bL) > 0.02) {
            return false
        }
        val l = lL.toInt(); val t = tL.toInt(); val r = rL.toInt(); val b = bL.toInt()
        val w = wL.toInt(); val h = hL.toInt()
        val node = RenderNode("exact clip")
        node.setPosition(l, t, r, b)
        outline.setRoundRect(0, 0, w, h, radX.toFloat())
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
        activeCanvas = null
        activeNode = null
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
        activeCanvas = null
        activeNode = null
    }

    private companion object {
        private const val MAX_CLIP_DIM = 16384L
        private const val MAX_CLIP_COORD = 1_000_000L
    }
}
