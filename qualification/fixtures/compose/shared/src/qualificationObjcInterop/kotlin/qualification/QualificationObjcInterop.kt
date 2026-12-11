package qualification

import kotlinx.cinterop.ExperimentalForeignApi
import qualificationobjc.QualificationArithmetic

@OptIn(ExperimentalForeignApi::class)
fun qualificationObjcAdvance(input: Int): Int = QualificationArithmetic.advance(input)
