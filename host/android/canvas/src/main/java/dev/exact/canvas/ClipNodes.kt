package dev.exact.canvas

import android.graphics.Canvas
import android.graphics.Matrix
import android.graphics.Outline
import android.graphics.RectF
import android.graphics.RenderNode

/**
 * Stack of [RenderNode] outline clips for exact integer-aligned circular
 * rounded-rectangle clips (opcode 4) in root replay.
 *
 * Clipping via `RenderNode.setOutline` + `setClipToOutline(true)` expresses the
 * clip as a node outline rather than `Canvas.clipPath`. Each node is positioned
 * at `(0, 0, r, b)` with its outline at `(l, t, r, b)` so inner recording keeps
 * the outer coordinate space without shifting `shiftX`/`shiftY` or rebasing
 * descendant transforms. Each clip allocates a fresh [RenderNode] so retained
 * display lists never alias a re-recorded node.
 */
internal class ClipNodes {
    internal class Open(
        val depth: Int,
        val node: RenderNode,
        val outer: Canvas,
        var parentPlacements: ArrayList<PaintedOrigins.Placement>?,
    )

    private val stack = ArrayList<Open>(4)
    private val outline = Outline()
    private val vals = FloatArray(9)

    var activeCanvas: Canvas? = null
        private set
    var activeNode: RenderNode? = null
        private set

    fun depth(): Int = stack.size

    fun topClipBase(): Int = if (stack.isEmpty()) 0 else stack[stack.size - 1].depth

    fun isTop(matrixDepth: Int): Boolean =
        stack.isNotEmpty() && stack[stack.size - 1].depth == matrixDepth

    fun setParentPlacements(p: ArrayList<PaintedOrigins.Placement>?) {
        stack[stack.size - 1].parentPlacements = p
    }

    fun tryPush(
        outer: Canvas,
        current: Matrix,
        rect: RectF,
        rx: Float,
        ry: Float,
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
        if (sx != sy || rx != ry) return false
        val rad = rx.toDouble() * sx
        if (rad <= 0.0 || !rad.isFinite()) return false
        val fl = rect.left.toDouble() * sx + vals[2]
        val ft = rect.top.toDouble() * sy + vals[5]
        val fr = rect.right.toDouble() * sx + vals[2]
        val fb = rect.bottom.toDouble() * sy + vals[5]
        val lL = Math.round(fl)
        val tL = Math.round(ft)
        val rL = Math.round(fr)
        val bL = Math.round(fb)
        if (fl != lL.toDouble() || ft != tL.toDouble() || fr != rL.toDouble() || fb != bL.toDouble()) {
            return false
        }
        if (lL < 0L || tL < 0L || rL <= lL || bL <= tL || rL > MAX_CLIP_DIM || bL > MAX_CLIP_DIM) {
            return false
        }
        val l = lL.toInt(); val t = tL.toInt(); val r = rL.toInt(); val b = bL.toInt()
        val node = RenderNode("exact clip")
        node.setPosition(0, 0, r, b)
        outline.setRoundRect(l, t, r, b, rad.toFloat())
        node.setOutline(outline)
        node.setClipToOutline(true)
        val inner = node.beginRecording(r, b)
        inner.setMatrix(current)
        stack.add(Open(matrixDepth, node, outer, parentPlacements))
        activeCanvas = inner
        activeNode = node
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
    }
}
