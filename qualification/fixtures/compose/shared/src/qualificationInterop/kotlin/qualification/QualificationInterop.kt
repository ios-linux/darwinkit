package qualification

import kotlinx.cinterop.ExperimentalForeignApi
import qualificationinterop.qualification_native_seed

@OptIn(ExperimentalForeignApi::class)
fun qualificationCSeed(): Int = qualification_native_seed()
