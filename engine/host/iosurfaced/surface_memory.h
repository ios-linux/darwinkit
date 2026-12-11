#pragma once

// All requests run on the service's serial queue. Surf owns the export until
// surfFree, and each reply dictionary retains its own reference.
static bool putSurfaceMemory(xpc_object_t reply, Surf* s) {
	if (!s->memory) {
		s->memory = xpc_shmem_create(s->mem, s->mapsize);
		if (!s->memory) return false;
	}
	xpc_dictionary_set_value(reply, "MemoryObject", s->memory);
	return true;
}
