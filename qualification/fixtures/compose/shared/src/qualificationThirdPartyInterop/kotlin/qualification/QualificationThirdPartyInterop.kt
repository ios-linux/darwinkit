package qualification

import kotlinx.cinterop.ExperimentalForeignApi
import kotlinx.cinterop.cstr
import kotlinx.cinterop.memScoped
import qualificationxxhash.XXH64

@OptIn(ExperimentalForeignApi::class)
fun qualificationXxh64(sample: String): String = memScoped {
    val input = sample.cstr
    XXH64(input.getPointer(this), sample.encodeToByteArray().size.toULong(), 0uL)
        .toString(16)
        .padStart(16, '0')
}
