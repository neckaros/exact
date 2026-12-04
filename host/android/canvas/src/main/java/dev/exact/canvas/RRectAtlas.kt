package dev.exact.canvas

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import java.nio.IntBuffer

/**
 * Per-player sprite atlas for small uniform rounded rectangles (and opaque
 * bordered rounded rectangles emitted as outer + inner fills).
 *
 * Accepts only exact integer device bounds and exact quarter-pixel radii /
 * inner bounds so the 1:1 blit matches direct vector rasterization without
 * snapping error. Used only on root UI-thread replay so no background worker
 * mutates the bitmap while RenderThread uploads it.
 */
internal class RRectAtlas {
    private var bitmap: Bitmap? = null
    private var canvas: Canvas? = null
    private val tilePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.FILL }
    private val drawPaint = Paint()

    private var cursorX = 0
    private var cursorY = 0
    private var rowHeight = 0

    private val tableH1 = LongArray(TABLE_CAP)
    private val tableH2 = LongArray(TABLE_CAP)
    private val tableMeta = LongArray(TABLE_CAP)
    private val tableUsed = BooleanArray(TABLE_CAP)
    private val srcL = ShortArray(TABLE_CAP)
    private val srcT = ShortArray(TABLE_CAP)
    private val srcR = ShortArray(TABLE_CAP)
    private val srcB = ShortArray(TABLE_CAP)
    private var count = 0

    private val src = Rect()
    private val dst = RectF()
    private val tileOuter = RectF()
    private val tileInner = RectF()
    private val matrixValues = FloatArray(9)

    /**
     * Try to draw opcode 2 (`FILL_RRECT`) and an immediately following concentric
     * inner opcode 2 from the atlas. Returns the number of ints consumed (`14` or
     * `28`), or `0` to fall back to regular Canvas drawing.
     */
    fun tryDrawOp(
        c: Canvas,
        b: IntBuffer,
        i: Int,
        n: Int,
        outerColor: Int,
        rect: RectF,
        radii: FloatArray,
        current: Matrix,
        values: FloatArray,
        shiftX: Float,
        shiftY: Float,
        identity: Matrix,
        atlasActive: Boolean,
        valuesValid: Boolean,
        allowFuse: Boolean = true,
    ): Int {
        val sx: Float; val ky: Float; val kx: Float; val sy: Float; val tx: Float; val ty: Float
        if (valuesValid) {
            sx = values[0]; ky = values[3]; kx = values[1]; sy = values[4]
            tx = values[2] - shiftX; ty = values[5] - shiftY
            if (kx != 0f || ky != 0f || sx <= 0f || sy <= 0f) return 0
        } else {
            current.getValues(matrixValues)
            sx = matrixValues[0]; ky = matrixValues[3]; kx = matrixValues[1]; sy = matrixValues[4]
            tx = matrixValues[2]; ty = matrixValues[5]
            if (kx != 0f || ky != 0f || matrixValues[6] != 0f || matrixValues[7] != 0f || matrixValues[8] != 1f || sx <= 0f || sy <= 0f) {
                return 0
            }
        }
        val wDev = rect.width() * sx
        val hDev = rect.height() * sy
        val wPx = Math.round(wDev)
        val hPx = Math.round(hDev)
        if (wPx < MIN_TILE || hPx < MIN_TILE || wPx > MAX_TILE || hPx > MAX_TILE) return 0
        if (wDev != wPx.toFloat() || hDev != hPx.toFloat()) return 0
        val x0 = rect.left * sx + tx
        val y0 = rect.top * sy + ty
        val xPx = Math.round(x0)
        val yPx = Math.round(y0)
        // Require exact integer device bounds on both near and far edges.
        if (x0 != xPx.toFloat() || y0 != yPx.toFloat()) return 0
        if (rect.right * sx + tx != (xPx + wPx).toFloat() || rect.bottom * sy + ty != (yPx + hPx).toFloat()) return 0
        val rxDev = radii[0] * sx
        val ryDev = radii[1] * sy

        var hasInner = false
        var innerColor = 0
        var innerDx = 0f; var innerDy = 0f; var innerW = 0f; var innerH = 0f
        var innerRx = 0f; var innerRy = 0f
        if (allowFuse && i + 28 <= n && b.get(i + 14) == 2) {
            val ix = Float.fromBits(b.get(i + 16)); val iy = Float.fromBits(b.get(i + 17))
            val iw = Float.fromBits(b.get(i + 18)); val ih = Float.fromBits(b.get(i + 19))
            val ir = ix + iw; val ib = iy + ih
            if (iw > 0f && ih > 0f && ir > ix && ib > iy && ix >= rect.left && iy >= rect.top && ir <= rect.right && ib <= rect.bottom) {
                var iUniform = true
                val r0 = Float.fromBits(b.get(i + 20)); val r1 = Float.fromBits(b.get(i + 21))
                for (k in 2 until 8 step 2) {
                    if (Float.fromBits(b.get(i + 20 + k)) != r0 || Float.fromBits(b.get(i + 21 + k)) != r1) {
                        iUniform = false
                        break
                    }
                }
                if (iUniform) {
                    val idx = (ix - rect.left) * sx
                    val idy = (iy - rect.top) * sy
                    val iwDev = iw * sx
                    val ihDev = ih * sy
                    val iDxQ = Math.round(idx * 4f); val iDyQ = Math.round(idy * 4f)
                    val iWQ = Math.round(iwDev * 4f); val iHQ = Math.round(ihDev * 4f)
                    val exactInner = iWQ > 0 && iHQ > 0 &&
                        ix * sx + tx == xPx + iDxQ * 0.25f &&
                        iy * sy + ty == yPx + iDyQ * 0.25f &&
                        ir * sx + tx == xPx + (iDxQ + iWQ) * 0.25f &&
                        ib * sy + ty == yPx + (iDyQ + iHQ) * 0.25f
                    if (exactInner) {
                        hasInner = true
                        innerColor = b.get(i + 15)
                        innerDx = idx; innerDy = idy
                        innerW = iwDev; innerH = ihDev
                        innerRx = r0 * sx; innerRy = r1 * sy
                    }
                }
            }
        }
        if (!atlasActive) c.setMatrix(identity)
        val ok = draw(
            c, x0, y0, wDev, hDev, rxDev, ryDev, outerColor,
            hasInner, innerDx, innerDy, innerW, innerH, innerRx, innerRy, innerColor,
        )
        if (!ok) {
            if (!atlasActive) c.setMatrix(current)
            return 0
        }
        return if (hasInner) 28 else 14
    }

    fun draw(
        target: Canvas,
        x0: Float,
        y0: Float,
        wDev: Float,
        hDev: Float,
        rxDev: Float,
        ryDev: Float,
        outerColor: Int,
        hasInner: Boolean,
        innerDx: Float,
        innerDy: Float,
        innerW: Float,
        innerH: Float,
        innerRx: Float,
        innerRy: Float,
        innerColor: Int,
    ): Boolean {
        val wPx = Math.round(wDev)
        val hPx = Math.round(hDev)
        if (wPx < MIN_TILE || hPx < MIN_TILE || wPx > MAX_TILE || hPx > MAX_TILE) return false
        if (wDev != wPx.toFloat() || hDev != hPx.toFloat()) return false
        val xPx = Math.round(x0)
        val yPx = Math.round(y0)
        if (x0 != xPx.toFloat() || y0 != yPx.toFloat()) return false

        val rxQ = Math.round(rxDev * 4f)
        val ryQ = Math.round(ryDev * 4f)
        if (rxDev != rxQ * 0.25f || ryDev != ryQ * 0.25f) return false
        val iDxQ = if (hasInner) Math.round(innerDx * 4f) else 0
        val iDyQ = if (hasInner) Math.round(innerDy * 4f) else 0
        val iWQ = if (hasInner) Math.round(innerW * 4f) else 0
        val iHQ = if (hasInner) Math.round(innerH * 4f) else 0
        val iRxQ = if (hasInner) Math.round(innerRx * 4f) else 0
        val iRyQ = if (hasInner) Math.round(innerRy * 4f) else 0
        if (hasInner) {
            if (iWQ <= 0 || iHQ <= 0 ||
                innerDx != iDxQ * 0.25f ||
                innerDy != iDyQ * 0.25f ||
                innerW != iWQ * 0.25f ||
                innerH != iHQ * 0.25f ||
                innerRx != iRxQ * 0.25f ||
                innerRy != iRyQ * 0.25f
            ) return false
        }

        var h1 = 0x100000001b3L
        var h2 = -0x61c8864680b583ebL
        fun mix(v: Int) {
            h1 = (h1 xor v.toLong()) * 0x100000001b3L
            h2 = h2 * 31L + v.toLong() + 0x9e3779b9L
        }
        mix(wPx); mix(hPx); mix(rxQ); mix(ryQ); mix(outerColor)
        if (hasInner) {
            mix(1); mix(iDxQ); mix(iDyQ); mix(iWQ); mix(iHQ); mix(iRxQ); mix(iRyQ); mix(innerColor)
        } else {
            mix(0)
        }
        val meta = (wPx.toLong() shl 48) or (hPx.toLong() shl 32) or (outerColor.toLong() and 0xffffffffL)

        var slot = findSlot(h1, h2, meta)
        if (slot < 0) {
            if (count >= MAX_ENTRIES) return false
            ensureBitmap() ?: return false
            val tileW = wPx + 2 * PAD
            val tileH = hPx + 2 * PAD
            if (!reserve(tileW, tileH)) return false
            val ax = cursorX - tileW
            val ay = cursorY
            val tc = canvas ?: return false
            tileOuter.set(
                (ax + PAD).toFloat(),
                (ay + PAD).toFloat(),
                (ax + PAD + wPx).toFloat(),
                (ay + PAD + hPx).toFloat(),
            )
            tilePaint.color = outerColor
            tc.drawRoundRect(tileOuter, rxQ * 0.25f, ryQ * 0.25f, tilePaint)
            if (hasInner) {
                tileInner.set(
                    ax + PAD + iDxQ * 0.25f,
                    ay + PAD + iDyQ * 0.25f,
                    ax + PAD + (iDxQ + iWQ) * 0.25f,
                    ay + PAD + (iDyQ + iHQ) * 0.25f,
                )
                tilePaint.color = innerColor
                if (iRxQ == 0 && iRyQ == 0) {
                    tc.drawRect(tileInner, tilePaint)
                } else {
                    tc.drawRoundRect(tileInner, iRxQ * 0.25f, iRyQ * 0.25f, tilePaint)
                }
            }
            slot = insertSlot(h1, h2, meta, ax, ay, ax + tileW, ay + tileH)
        }

        val bmp = bitmap ?: return false
        src.set(srcL[slot].toInt(), srcT[slot].toInt(), srcR[slot].toInt(), srcB[slot].toInt())
        dst.set((xPx - PAD).toFloat(), (yPx - PAD).toFloat(), (xPx + wPx + PAD).toFloat(), (yPx + hPx + PAD).toFloat())
        target.drawBitmap(bmp, src, dst, drawPaint)
        return true
    }

    private fun ensureBitmap(): Bitmap? {
        bitmap?.let { return it }
        return freshBitmap()
    }

    private fun freshBitmap(): Bitmap? {
        val bmp: Bitmap? = Bitmap.createBitmap(ATLAS_SIZE, ATLAS_SIZE, Bitmap.Config.ARGB_8888)
        bmp ?: return null
        bitmap = bmp
        canvas = Canvas(bmp)
        cursorX = 0
        cursorY = 0
        rowHeight = 0
        tableUsed.fill(false)
        count = 0
        return bmp
    }

    private fun reserve(tileW: Int, tileH: Int): Boolean {
        if (cursorX + tileW > ATLAS_SIZE) {
            cursorX = 0
            cursorY += rowHeight
            rowHeight = 0
        }
        if (cursorY + tileH > ATLAS_SIZE) return false
        cursorX += tileW
        if (tileH > rowHeight) rowHeight = tileH
        return true
    }

    private fun findSlot(h1: Long, h2: Long, meta: Long): Int {
        var idx = (h1.toInt() and TABLE_MASK)
        while (tableUsed[idx]) {
            if (tableH1[idx] == h1 && tableH2[idx] == h2 && tableMeta[idx] == meta) return idx
            idx = (idx + 1) and TABLE_MASK
        }
        return -1
    }

    private fun insertSlot(h1: Long, h2: Long, meta: Long, l: Int, t: Int, r: Int, b: Int): Int {
        var idx = (h1.toInt() and TABLE_MASK)
        while (tableUsed[idx]) {
            idx = (idx + 1) and TABLE_MASK
        }
        tableUsed[idx] = true
        tableH1[idx] = h1
        tableH2[idx] = h2
        tableMeta[idx] = meta
        srcL[idx] = l.toShort()
        srcT[idx] = t.toShort()
        srcR[idx] = r.toShort()
        srcB[idx] = b.toShort()
        count++
        return idx
    }

    companion object {
        private const val ATLAS_SIZE = 512
        private const val PAD = 1
        private const val MIN_TILE = 8
        private const val MAX_TILE = 96
        private const val TABLE_CAP = 512
        private const val TABLE_MASK = TABLE_CAP - 1
        internal const val MAX_ENTRIES = 256
    }
}
