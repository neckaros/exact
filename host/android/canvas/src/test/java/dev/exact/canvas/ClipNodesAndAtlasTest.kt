package dev.exact.canvas

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.HardwareRenderer
import android.graphics.Matrix
import android.graphics.RectF
import android.graphics.RenderNode
import java.nio.IntBuffer
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [31], manifest = Config.NONE)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class ClipNodesAndAtlasTest {
    private fun f(v: Float) = v.toRawBits()
    private fun f(v: Int) = v.toFloat().toRawBits()

    private fun matrixOp(sx: Float = 1f, ky: Float = 0f, kx: Float = 0f, sy: Float = 1f, tx: Float = 0f, ty: Float = 0f) =
        intArrayOf(1, f(sx), f(ky), f(kx), f(sy), f(tx), f(ty))

    private fun rrectOp(color: Int, x: Float, y: Float, w: Float, h: Float, r: Float) =
        intArrayOf(2, color, f(x), f(y), f(w), f(h), f(r), f(r), f(r), f(r), f(r), f(r), f(r), f(r))

    private fun rectOp(color: Int, x: Float, y: Float, w: Float, h: Float) =
        rrectOp(color, x, y, w, h, 0f)

    private fun clipRRectOp(x: Float, y: Float, w: Float, h: Float, r: Float) =
        intArrayOf(4, f(x), f(y), f(w), f(h), f(r), f(r), f(r), f(r), f(r), f(r), f(r), f(r))

    // Backdrop filter (op 42): 1 step, saturate(0.0) (kind 2).
    private fun desaturateBackdrop(x: Float, y: Float, w: Float, h: Float) =
        intArrayOf(42, 1, 2, f(0f), f(x), f(y), f(w), f(h)) + IntArray(8)

    private fun ringOp(
        color: Int,
        ox: Float, oy: Float, ow: Float, oh: Float, orad: Float,
        ix: Float, iy: Float, iw: Float, ih: Float, irad: Float,
    ) = intArrayOf(
        19, color,
        f(ox), f(oy), f(ow), f(oh), f(orad), f(orad), f(orad), f(orad), f(orad), f(orad), f(orad), f(orad),
        f(ix), f(iy), f(iw), f(ih), f(irad), f(irad), f(irad), f(irad), f(irad), f(irad), f(irad), f(irad),
    )

    private fun renderNode(node: RenderNode, w: Int, h: Int): Bitmap {
        val drawn = HardwareRenderer::class.java.getDeclaredMethod(
            "createHardwareBitmap",
            RenderNode::class.java,
            Int::class.javaPrimitiveType,
            Int::class.javaPrimitiveType,
        ).invoke(null, node, w, h) as Bitmap
        return drawn.copy(Bitmap.Config.ARGB_8888, false)
    }

    @Test
    fun retainedClipNodesStayIsolatedAcrossRecordings() {
        val player = Player(emptyMap()).apply { width = 100; height = 100 }
        val nodeA = RenderNode("A").apply { setPosition(0, 0, 100, 100) }
        val opsA = matrixOp() + clipRRectOp(0f, 0f, 40f, 40f, 8f) + rectOp(Color.RED, 0f, 0f, 40f, 40f) + intArrayOf(6)
        player.replay(nodeA.beginRecording(100, 100), IntBuffer.wrap(opsA), 0, opsA.size)
        nodeA.endRecording()

        val nodeB = RenderNode("B").apply { setPosition(0, 0, 100, 100) }
        val opsB = matrixOp() + clipRRectOp(50f, 50f, 40f, 40f, 8f) + rectOp(Color.BLUE, 50f, 50f, 40f, 40f) + intArrayOf(6)
        player.replay(nodeB.beginRecording(100, 100), IntBuffer.wrap(opsB), 0, opsB.size)
        nodeB.endRecording()

        val bmpA = renderNode(nodeA, 100, 100)
        assertEquals("recording B must not clobber retained clip node in A", Color.RED, bmpA.getPixel(20, 20))
        assertEquals("rounded outline must clip corner (0,0)", Color.TRANSPARENT, bmpA.getPixel(0, 0))
        val bmpB = renderNode(nodeB, 100, 100)
        assertEquals(Color.BLUE, bmpB.getPixel(70, 70))
        assertEquals("rounded outline must clip corner (50,50)", Color.TRANSPARENT, bmpB.getPixel(50, 50))
    }

    @Test
    fun siblingAndNestedBackdropsPreserveClipNodeContent() {
        val player = Player(emptyMap()).apply { width = 100; height = 100 }

        // Sibling backdrop after a rounded clip must not move or erase the clipped content.
        val sibling = RenderNode("sibling").apply { setPosition(0, 0, 100, 100) }
        val siblingOps = matrixOp() +
            clipRRectOp(0f, 0f, 40f, 40f, 8f) +
            rectOp(Color.RED, 0f, 0f, 40f, 40f) +
            intArrayOf(6) +
            desaturateBackdrop(50f, 0f, 40f, 40f)
        player.replay(sibling.beginRecording(100, 100), IntBuffer.wrap(siblingOps), 0, siblingOps.size)
        sibling.endRecording()
        assertEquals(Color.RED, renderNode(sibling, 100, 100).getPixel(20, 20))

        // Backdrop inside an open rounded clip must filter what the clip drew.
        val nested = RenderNode("nested").apply { setPosition(0, 0, 100, 100) }
        val nestedOps = matrixOp() +
            clipRRectOp(10f, 10f, 80f, 80f, 8f) +
            rectOp(Color.RED, 10f, 10f, 80f, 80f) +
            desaturateBackdrop(20f, 20f, 40f, 40f) +
            intArrayOf(6)
        player.replay(nested.beginRecording(100, 100), IntBuffer.wrap(nestedOps), 0, nestedOps.size)
        nested.endRecording()
        val px = renderNode(nested, 100, 100).getPixel(40, 40)
        assertEquals("desaturated red must be grey", Color.red(px), Color.green(px))
        assertEquals("desaturated red must be grey", Color.green(px), Color.blue(px))
        assertTrue("desaturated red must be non-black", Color.red(px) > 20)
    }

    @Test
    fun scrollGroupInsideRoundedClipDrawsAtClipCoordinates() {
        val groupNode = RenderNode("group")
        val player = Player(emptyMap()).apply {
            width = 100; height = 100
            group = { groupNode }
        }
        val page = RenderNode("page").apply { setPosition(0, 0, 100, 100) }
        val ops = matrixOp() +
            clipRRectOp(0f, 60f, 100f, 30f, 8f) +
            intArrayOf(20, 1) +
            matrixOp() +
            rectOp(Color.RED, 0f, 60f, 100f, 30f) +
            intArrayOf(21, 6)
        player.replay(page.beginRecording(100, 100), IntBuffer.wrap(ops), 0, ops.size)
        page.endRecording()
        assertEquals(Color.RED, renderNode(page, 100, 100).getPixel(50, 75))
    }

    @Test
    fun paintedOriginsInsideClipNodeDoesNotDoubleOffset() {
        val origins = PaintedOrigins()
        val hosted = RenderNode("hosted").apply { setPosition(0, 0, 20, 20) }
        val player = Player(emptyMap()).apply {
            width = 100; height = 100
            this.origins = origins
            density = { 1f }
            native = { id -> if (id == 7) hosted else null }
        }
        val page = RenderNode("page").apply { setPosition(0, 0, 100, 100) }
        // Op 28: [28, id, kind, x, y, w, h, r0..r7, propsByteLen]
        val nativeOp = intArrayOf(28, 7, 0, f(20f), f(15f), f(20f), f(20f)) + IntArray(8) + intArrayOf(0)
        val ops = matrixOp() +
            clipRRectOp(10f, 10f, 80f, 80f, 8f) +
            nativeOp +
            intArrayOf(6)
        origins.record(null, listOf(PaintedOrigins.Placement(page, 0f, 0f)))
        player.replay(page.beginRecording(100, 100), IntBuffer.wrap(ops), 0, ops.size, into = page)
        page.endRecording()

        val mapped = FloatArray(2)
        val localToReader = Matrix()
        assertTrue(origins.transform(hosted, localToReader))
        localToReader.mapPoints(mapped)
        assertEquals(20f, mapped[0], 1e-2f)
        assertEquals(15f, mapped[1], 1e-2f)

        // Scroll group closing inside an open ClipNodes must not overwrite root placements.
        val origins2 = PaintedOrigins()
        val rootSibling = RenderNode("root-sibling").apply { setPosition(0, 0, 10, 10) }
        val inGroupHosted = RenderNode("in-group-hosted").apply { setPosition(0, 0, 10, 10) }
        val groupNode = RenderNode("scroll-group")
        val player2 = Player(emptyMap()).apply {
            width = 100; height = 100
            this.origins = origins2
            density = { 1f }
            group = { groupNode }
            native = { id -> when (id) { 1 -> rootSibling; 2 -> inGroupHosted; else -> null } }
        }
        val page2 = RenderNode("page2").apply { setPosition(0, 0, 100, 100) }
        val siblingOp = intArrayOf(28, 1, 0, f(4f), f(4f), f(10f), f(10f)) + IntArray(8) + intArrayOf(0)
        val groupHostedOp = intArrayOf(28, 2, 0, f(20f), f(20f), f(10f), f(10f)) + IntArray(8) + intArrayOf(0)
        val ops2 = matrixOp() +
            siblingOp +
            clipRRectOp(10f, 10f, 80f, 80f, 8f) +
            intArrayOf(20, 1) +
            matrixOp() +
            groupHostedOp +
            intArrayOf(21, 6)
        origins2.record(null, listOf(PaintedOrigins.Placement(page2, 0f, 0f)))
        player2.replay(page2.beginRecording(100, 100), IntBuffer.wrap(ops2), 0, ops2.size)
        page2.endRecording()

        val siblingPt = FloatArray(2)
        val siblingMat = Matrix()
        assertTrue("root sibling before ClipNodes must remain placed", origins2.transform(rootSibling, siblingMat))
        siblingMat.mapPoints(siblingPt)
        assertEquals(4f, siblingPt[0], 1e-2f)
        assertEquals(4f, siblingPt[1], 1e-2f)

        val groupPt = FloatArray(2)
        val groupMat = Matrix()
        assertTrue("hosted view inside scroll group inside ClipNodes must remain placed", origins2.transform(inGroupHosted, groupMat))
        groupMat.mapPoints(groupPt)
        assertEquals(20f, groupPt[0], 1e-2f)
        assertEquals(20f, groupPt[1], 1e-2f)
    }

    @Test
    fun clipNodesRejectsFractionalNonUniformRotatedAndSoftware() {
        val clipNodes = ClipNodes()
        val root = RenderNode("root").apply { setPosition(0, 0, 200, 200) }
        val outerCanvas = root.beginRecording(200, 200)
        val identity = Matrix()

        // Fractional bounds fall back to clipPath to preserve subpixel edges.
        assertFalse(clipNodes.tryPush(outerCanvas, identity, RectF(10.5f, 10.5f, 50.5f, 50.5f), 8f, 8f, 1, null))
        assertFalse(clipNodes.tryPush(outerCanvas, identity, RectF(10.01f, 10f, 50f, 50f), 8f, 8f, 1, null))
        val nonUniform = Matrix().apply { setScale(2f, 3f) }
        assertFalse(clipNodes.tryPush(outerCanvas, nonUniform, RectF(0f, 0f, 20f, 20f), 4f, 4f, 1, null))
        // Elliptical radii (rx != ry) fall back to clipPath.
        val hugeScale = Matrix().apply { setScale(65536f, 65536f) }
        assertFalse(
            clipNodes.tryPush(
                outerCanvas,
                hugeScale,
                RectF(0f, 0f, 64f / 65536f, 64f / 65536f),
                32f / 65536f,
                8f / 65536f,
                1,
                null,
            ),
        )
        val rotated = Matrix().apply { setRotate(15f) }
        assertFalse(clipNodes.tryPush(outerCanvas, rotated, RectF(0f, 0f, 20f, 20f), 4f, 4f, 1, null))
        val swCanvas = Canvas(Bitmap.createBitmap(40, 40, Bitmap.Config.ARGB_8888))
        assertFalse(clipNodes.tryPush(swCanvas, identity, RectF(0f, 0f, 20f, 20f), 4f, 4f, 1, null))
        root.endRecording()
    }

    @Test
    fun rrectAtlasCombinesConcentricPairHandlesOverflowAndMatchesDirectDraw() {
        val atlas = RRectAtlas()
        val bmp = Bitmap.createBitmap(128, 128, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bmp)
        val identity = Matrix()
        val values = floatArrayOf(1f, 0f, 10f, 0f, 1f, 12f, 0f, 0f, 1f)
        val current = Matrix().apply { setTranslate(10f, 12f) }
        val rect = RectF(0f, 0f, 32f, 32f)
        val radii = floatArrayOf(16f, 16f, 16f, 16f, 16f, 16f, 16f, 16f)

        val single = IntBuffer.wrap(rrectOp(Color.RED, 0f, 0f, 32f, 32f, 16f))
        assertEquals(
            14,
            atlas.tryDrawOp(canvas, single, 0, single.capacity(), Color.RED, rect, radii, current, values, 0f, 0f, identity, false, true),
        )
        val directRef = Bitmap.createBitmap(128, 128, Bitmap.Config.ARGB_8888)
        val directCanvas = Canvas(directRef)
        val refPaint = android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG).apply {
            style = android.graphics.Paint.Style.FILL
            color = Color.RED
        }
        directCanvas.setMatrix(current)
        directCanvas.drawRoundRect(rect, 16f, 16f, refPaint)
        assertBitmapsEqual(directRef, bmp, 0, "software atlas single rrect vs direct draw")

        bmp.eraseColor(Color.TRANSPARENT)
        directRef.eraseColor(Color.TRANSPARENT)
        val pair = IntBuffer.wrap(
            rrectOp(Color.WHITE, 0f, 0f, 32f, 32f, 16f) +
                rrectOp(Color.BLUE, 4f, 4f, 24f, 24f, 12f),
        )
        assertEquals(
            28,
            atlas.tryDrawOp(canvas, pair, 0, pair.capacity(), Color.WHITE, rect, radii, current, values, 0f, 0f, identity, false, true),
        )
        refPaint.color = Color.WHITE
        directCanvas.drawRoundRect(rect, 16f, 16f, refPaint)
        refPaint.color = Color.BLUE
        directCanvas.drawRoundRect(RectF(4f, 4f, 28f, 28f), 12f, 12f, refPaint)
        assertBitmapsEqual(directRef, bmp, 20, "software atlas fused pair vs direct draw")

        // Tiny (<8px), oversized (>96px), rotated, fractional placement, and non-exact inner fall back.
        assertEquals(0, atlas.tryDrawOp(canvas, single, 0, single.capacity(), Color.RED, RectF(0f, 0f, 4f, 4f), radii, current, values, 0f, 0f, identity, false, true))
        assertEquals(0, atlas.tryDrawOp(canvas, single, 0, single.capacity(), Color.RED, RectF(0f, 0f, 120f, 120f), radii, current, values, 0f, 0f, identity, false, true))
        val rotValues = floatArrayOf(0.866f, -0.5f, 0f, 0.5f, 0.866f, 0f, 0f, 0f, 1f)
        assertEquals(0, atlas.tryDrawOp(canvas, single, 0, single.capacity(), Color.RED, rect, radii, current, rotValues, 0f, 0f, identity, false, true))
        val fracValues = floatArrayOf(1f, 0f, 10.015f, 0f, 1f, 12f, 0f, 0f, 1f)
        assertEquals(0, atlas.tryDrawOp(canvas, single, 0, single.capacity(), Color.RED, rect, radii, current, fracValues, 0f, 0f, identity, false, true))
        assertFalse(atlas.draw(canvas, 0f, 0f, 16f, 16f, 4f, 4f, Color.WHITE, true, 4f, 4f, 0.05f, 8f, 0f, 0f, Color.BLUE))
        assertFalse(atlas.draw(canvas, 0f, 0f, 16f, 16f, 4f, 4f, Color.WHITE, true, 4f, 4f, 1.015f, 8f, 0f, 0f, Color.BLUE))
        // Under an in-canvas or outer clip (allowFuse = false), only the outer op (14 words) is consumed.
        assertEquals(
            14,
            atlas.tryDrawOp(canvas, pair, 0, pair.capacity(), Color.WHITE, rect, radii, current, values, 0f, 0f, identity, false, true, allowFuse = false),
        )

        // Filling past MAX_ENTRIES falls back (returns false) instead of reallocating and thrashing.
        val capAtlas = RRectAtlas()
        var accepted = 0
        var rejected = 0
        for (k in 0 until RRectAtlas.MAX_ENTRIES + 20) {
            val col = Color.argb(255, k and 0xff, (k shr 8) and 0xff, 128)
            if (capAtlas.draw(canvas, 0f, 0f, 12f, 12f, 4f, 4f, col, false, 0f, 0f, 0f, 0f, 0f, 0f, 0)) {
                accepted++
            } else {
                rejected++
            }
        }
        assertEquals("atlas must accept exactly MAX_ENTRIES distinct shapes", RRectAtlas.MAX_ENTRIES, accepted)
        assertEquals("entries beyond atlas capacity must fall back cleanly", 20, rejected)
    }

    private fun assertBitmapsEqual(
        expected: Bitmap,
        actual: Bitmap,
        maxDiff: Int,
        label: String,
        x0: Int = 0,
        y0: Int = 0,
        x1: Int = expected.width,
        y1: Int = expected.height,
    ) {
        assertEquals("$label width", expected.width, actual.width)
        assertEquals("$label height", expected.height, actual.height)
        for (y in y0 until y1) {
            for (x in x0 until x1) {
                val e = expected.getPixel(x, y)
                val a = actual.getPixel(x, y)
                if (e == a) continue
                val ae = Color.alpha(e); val aa = Color.alpha(a)
                val da = Math.abs(ae - aa)
                val dr = Math.abs((Color.red(e) * ae + 127) / 255 - (Color.red(a) * aa + 127) / 255)
                val dg = Math.abs((Color.green(e) * ae + 127) / 255 - (Color.green(a) * aa + 127) / 255)
                val db = Math.abs((Color.blue(e) * ae + 127) / 255 - (Color.blue(a) * aa + 127) / 255)
                if (da > maxDiff || dr > maxDiff || dg > maxDiff || db > maxDiff) {
                    fail("$label mismatch at ($x,$y): expected #${Integer.toHexString(e)}, got #${Integer.toHexString(a)}")
                }
            }
        }
    }

    @Test
    fun playerHardwareReplayRendersAtlasClipAndRingStroke() {
        val ops = matrixOp() +
            // 1. Integer-placed bordered rounded rect (fused atlas hit) + ringStroke.
            matrixOp(tx = 20f, ty = 20f) +
            rrectOp(Color.WHITE, 0f, 0f, 32f, 32f, 16f) +
            rrectOp(Color.GREEN, 3f, 3f, 26f, 26f, 13f) +
            matrixOp(tx = 60f, ty = 20f) +
            ringOp(Color.YELLOW, 0f, 0f, 32f, 32f, 10f, 3f, 3f, 26f, 26f, 7f) +
            // 2. Fractional 8x8 circle at (8.5, 8.5): must fall back to direct draw to keep full coverage.
            matrixOp(tx = 8.5f, ty = 8.5f) +
            rrectOp(Color.MAGENTA, 0f, 0f, 8f, 8f, 4f) +
            // 3. Outline-clipped concentric pair: fusion must be disabled under ClipNodes.
            matrixOp(tx = 0f, ty = 60f) +
            clipRRectOp(8f, 8f, 16f, 16f, 8f) +
            rrectOp(Color.RED, 0f, 0f, 32f, 32f, 8f) +
            rrectOp(Color.BLUE, 2f, 2f, 28f, 28f, 6f) +
            intArrayOf(6) +
            // 4. Thin inner fill at x=4.12, width=0.13: quantization error rejects atlas fusion.
            matrixOp(tx = 50f, ty = 60f) +
            rrectOp(Color.RED, 0f, 0f, 32f, 32f, 8f) +
            rrectOp(Color.BLUE, 4.12f, 6f, 0.13f, 18f, 0f) +
            // 5. Standalone integer-placed rounded rect (single atlas hit).
            matrixOp(tx = 92f, ty = 60f) +
            rrectOp(Color.CYAN, 0f, 0f, 20f, 20f, 6f)

        fun renderWithAtlas(enable: Boolean): Bitmap {
            val player = Player(emptyMap()).apply { width = 120; height = 120; allowAtlas = enable }
            val page = RenderNode("page-$enable").apply { setPosition(0, 0, 120, 120) }
            player.replay(page.beginRecording(120, 120), IntBuffer.wrap(ops), 0, ops.size)
            page.endRecording()
            return renderNode(page, 120, 120)
        }

        val bmpAtlas = renderWithAtlas(true)
        val bmpDirect = renderWithAtlas(false)
        // Fractional circle and thin inner fill fall back to direct draw -> exact 0 diff.
        // Outline-clipped pair disables fusion (2 separate draws -> <= 4/255 AA diff vs >80/255 if fused).
        assertBitmapsEqual(bmpDirect, bmpAtlas, 0, "fractional 8x8 circle", 8, 8, 18, 18)
        assertBitmapsEqual(bmpDirect, bmpAtlas, 4, "outline-clipped concentric pair", 0, 60, 32, 92)
        assertBitmapsEqual(bmpDirect, bmpAtlas, 24, "thin inner fill", 50, 60, 82, 92)
        assertEquals("thin inner fill pixel must match direct draw exactly", bmpDirect.getPixel(54, 72), bmpAtlas.getPixel(54, 72))
        // Integer-placed atlas tiles match within CPU-vs-HWUI 1px arc AA tolerance across the full frame.
        assertBitmapsEqual(bmpDirect, bmpAtlas, 24, "full frame atlas vs direct")
        assertEquals(Color.GREEN, bmpAtlas.getPixel(36, 36))
        assertEquals(Color.WHITE, bmpAtlas.getPixel(22, 36))
        assertEquals(Color.YELLOW, bmpAtlas.getPixel(61, 36))
        assertEquals("ringStroke interior must stay transparent", Color.TRANSPARENT, bmpAtlas.getPixel(76, 36))
        assertEquals("fractional 8x8 circle must keep full center alpha", 255, Color.alpha(bmpAtlas.getPixel(10, 9)))

        // Large translation after ClipNodes opens: without shiftX rebasing, tx = -2^24 inside a clip
        // at x = 1 keeps exact placement for a rect at x = 2^24 + 4 (no float -2^24 - 1 rounding).
        val bigTx = 16_777_216f
        val bigOps = matrixOp() +
            clipRRectOp(1f, 0f, 30f, 30f, 4f) +
            matrixOp(tx = -bigTx, ty = 0f) +
            rectOp(Color.RED, bigTx + 4f, 4f, 10f, 10f) +
            intArrayOf(6)
        val bigPage = RenderNode("big-tx").apply { setPosition(0, 0, 40, 40) }
        val bigPlayer = Player(emptyMap()).apply { width = 40; height = 40 }
        bigPlayer.replay(bigPage.beginRecording(40, 40), IntBuffer.wrap(bigOps), 0, bigOps.size)
        bigPage.endRecording()
        val bigBmp = renderNode(bigPage, 40, 40)
        assertEquals("x=3 must stay transparent (exact start at x=4)", Color.TRANSPARENT, bigBmp.getPixel(3, 8))
        assertEquals("x=4 must be red without -2^24 - 1 shift rounding", Color.RED, bigBmp.getPixel(4, 8))
    }

    @Test
    fun earlyExitAndExceptionInsideClipFilterUnwindCleanly() {
        val groupNode = RenderNode("group")
        var throwOnImage = false
        val player = Player(emptyMap()).apply {
            width = 100; height = 100
            group = { groupNode }
            image = { if (throwOnImage) throw IllegalStateException("boom") else null }
        }
        // Open group (op 20), then filter (op 53: blur 4px), then stop early without closing either.
        val earlyOps = matrixOp() +
            intArrayOf(20, 1) +
            intArrayOf(53, 8, f(10f), f(10f), f(40f), f(40f), 1, 0, f(4f), f(4f)) +
            rectOp(Color.RED, 10f, 10f, 30f, 30f)
        val page = RenderNode("early").apply { setPosition(0, 0, 100, 100) }
        player.replay(page.beginRecording(100, 100), IntBuffer.wrap(earlyOps), 0, earlyOps.size)
        page.endRecording()

        // Throw inside CLIP_RRECT -> FILTER_BEGIN -> IMAGE (op 8: [8, id, x, y, w, h]):
        // finally must unwind filters, clipNodes, shift, and matrixDepth cleanly.
        throwOnImage = true
        val throwOps = matrixOp() +
            clipRRectOp(10f, 10f, 80f, 80f, 8f) +
            intArrayOf(53, 8, f(10f), f(10f), f(40f), f(40f), 1, 0, f(4f), f(4f)) +
            intArrayOf(8, 1, f(10f), f(10f), f(20f), f(20f))
        val failPage = RenderNode("fail").apply { setPosition(0, 0, 100, 100) }
        val failCanvas = failPage.beginRecording(100, 100)
        val initialSaveCount = failCanvas.saveCount
        try {
            player.replay(failCanvas, IntBuffer.wrap(throwOps), 0, throwOps.size)
            fail("expected exception from image callback")
        } catch (_: IllegalStateException) {
            // expected
        } finally {
            assertEquals("replay finally must restore canvas saveCount after throw", initialSaveCount, failCanvas.saveCount)
            failPage.endRecording()
        }
        throwOnImage = false

        // A subsequent replay on the same Player must succeed with clean state (no stale filter entry).
        val page2 = RenderNode("after").apply { setPosition(0, 0, 100, 100) }
        val normalOps = matrixOp() + rectOp(Color.BLUE, 0f, 0f, 40f, 40f)
        player.replay(page2.beginRecording(100, 100), IntBuffer.wrap(normalOps), 0, normalOps.size)
        page2.endRecording()
        assertEquals(Color.BLUE, renderNode(page2, 100, 100).getPixel(20, 20))

        // ClipNodes clears activeCanvas and activeNode on pop() and abortTo().
        val clipNodes = ClipNodes()
        val root = RenderNode("root").apply { setPosition(0, 0, 100, 100) }
        val outer = root.beginRecording(100, 100)
        assertTrue(clipNodes.tryPush(outer, Matrix(), RectF(10f, 10f, 50f, 50f), 8f, 8f, 1, null))
        assertNotNull(clipNodes.activeCanvas)
        assertNotNull(clipNodes.activeNode)
        clipNodes.pop(Matrix())
        assertNull(clipNodes.activeCanvas)
        assertNull(clipNodes.activeNode)
        assertTrue(clipNodes.tryPush(outer, Matrix(), RectF(10f, 10f, 50f, 50f), 8f, 8f, 1, null))
        clipNodes.abortTo(0)
        assertNull(clipNodes.activeCanvas)
        assertNull(clipNodes.activeNode)
        root.endRecording()
    }
}
