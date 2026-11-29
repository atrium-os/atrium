extends RefCounted

# The fixture launcher gives this producer a private duplex pipe to one worker.
const SET := 0x40
const CLEAR := 0x41
const COMMIT := 0x31
const MESH := 0x1008
const INSTANCE := 0x100d
const ENVIRONMENT := 0x100b
const CAMERA := 0x100c

var pipe: FileAccess
var handle := PackedByteArray()
var version := 0
var accepted := {}

func packet(op: int, flags: int, body: PackedByteArray) -> void:
	var header := PackedByteArray([1, 1, 0, 0, 0, 0, 0, 0, 0, 0])
	header.encode_u16(2, op)
	header.encode_u16(4, flags)
	header.encode_u32(6, body.size())
	pipe.store_buffer(header + body)
	pipe.flush()

func response_header(op: int, size: int) -> bool:
	var header := pipe.get_buffer(10)
	return header.size() == 10 and header.decode_u16(0) == 257 and header.decode_u16(2) == op \
			and header.decode_u16(4) == 4 and header.decode_u32(6) == size

func reply(op: int, size: int) -> PackedByteArray:
	if not response_header(op, size):
		return PackedByteArray()
	return pipe.get_buffer(size)

func begin(stream: FileAccess) -> bool:
	pipe = stream
	packet(1, 2, PackedByteArray())
	handle = reply(1, 24)
	return handle.size() == 24

func varuint(n: int) -> PackedByteArray:
	var bytes := PackedByteArray()
	while n >= 128:
		bytes.append((n & 127) | 128)
		n >>= 7
	bytes.append(n)
	return bytes

func rgb(c: Color) -> PackedByteArray:
	return PackedFloat32Array([c.r, c.g, c.b]).to_byte_array()

# One static, indexed triangle surface per ArrayMesh in this profile.
func geometry(mesh: ArrayMesh) -> PackedByteArray:
	if mesh.get_surface_count() != 1 or mesh.surface_get_primitive_type(0) != Mesh.PRIMITIVE_TRIANGLES:
		return PackedByteArray()
	var arrays := mesh.surface_get_arrays(0)
	var points: PackedVector3Array = arrays[Mesh.ARRAY_VERTEX]
	var indices: PackedInt32Array = arrays[Mesh.ARRAY_INDEX]
	if points.size() < 3 or points.size() > 256 or indices.is_empty() or indices.size() > 384 or indices.size() % 3 != 0:
		return PackedByteArray()
	var bytes := varuint(points.size()) + points.to_byte_array() + varuint(indices.size() / 3)
	for index in indices:
		if index < 0 or index >= points.size():
			return PackedByteArray()
		bytes.append(index)
	return bytes

func instance_bytes(node: MeshInstance3D, mesh_id: int) -> PackedByteArray:
	var material := node.get_active_material(0) as StandardMaterial3D
	if material == null or material.albedo_texture != null or material.metallic != 0.0:
		return PackedByteArray()
	var result := varuint(mesh_id) + rgb(material.albedo_color.srgb_to_linear())
	var t := node.global_transform
	for row in 3:
		result.append_array(PackedFloat32Array([t.basis.x[row], t.basis.y[row], t.basis.z[row], t.origin[row]]).to_byte_array())
	return result

func camera_bytes(view: Viewport) -> PackedByteArray:
	var camera := view.get_camera_3d()
	if camera == null or camera.projection != Camera3D.PROJECTION_PERSPECTIVE or camera.keep_aspect != Camera3D.KEEP_HEIGHT:
		return PackedByteArray()
	var dimensions := view.get_visible_rect().size
	var t := camera.get_camera_transform()
	var vertical := t.basis.y * (2.0 * tan(deg_to_rad(camera.fov) / 2.0))
	var horizontal := t.basis.x * vertical.length() * dimensions.aspect()
	return PackedVector3Array([t.origin, t.origin - t.basis.z - (horizontal + vertical) / 2.0, horizontal, vertical]).to_byte_array()

# Node IDs are local to the fixture. Entries contain the op and its typed
# payload. Keeping the accepted records makes a refused commit retryable.
func publish(records: Dictionary) -> bool:
	for id: int in records:
		var record: Array = records[id]
		var params: PackedByteArray = record[1]
		if params.is_empty():
			return false
	for id: int in records:
		if accepted.get(id) != records[id]:
			var params: PackedByteArray = records[id][1]
			packet(SET, 0, varuint(id) + varuint(records[id][0]) + varuint(params.size()) + params)
	for id: int in accepted:
		if not records.has(id):
			packet(CLEAR, 0, varuint(id))
	var expected := PackedByteArray()
	expected.resize(8)
	expected.encode_u64(0, version)
	packet(COMMIT, 2, handle + expected)
	var ack := reply(COMMIT, 16)
	if ack.size() != 16 or ack.decode_u64(0) != version + 1 or ack.decode_u64(8) != version + 1:
		return false
	accepted = records.duplicate()
	version += 1
	return true
