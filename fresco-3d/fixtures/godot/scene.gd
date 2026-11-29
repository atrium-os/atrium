extends SceneTree

const Producer = preload("res://producer.gd")
var view := SubViewport.new()
var producer := Producer.new()
var floor_node := MeshInstance3D.new()
var panel := MeshInstance3D.new()
var camera := Camera3D.new()
var world_env := WorldEnvironment.new()
var quad := ArrayMesh.new()
var geometry_bytes := PackedByteArray()

func _initialize() -> void:
	run.call_deferred()

func material(linear: Color) -> StandardMaterial3D:
	var result := StandardMaterial3D.new()
	result.albedo_color = linear.linear_to_srgb()
	return result

func setup(green: bool) -> void:
	view.size = Vector2i(80, 60)
	root.add_child(view)
	var arrays := []
	arrays.resize(Mesh.ARRAY_MAX)
	arrays[Mesh.ARRAY_VERTEX] = PackedVector3Array([Vector3(-1,0,0), Vector3(1,0,0), Vector3(1,1,0), Vector3(-1,1,0)])
	arrays[Mesh.ARRAY_INDEX] = PackedInt32Array([0,1,2,0,2,3])
	quad.add_surface_from_arrays(Mesh.PRIMITIVE_TRIANGLES, arrays)
	quad.surface_set_material(0, material(Color.WHITE))
	for node in [floor_node, panel, world_env, camera]:
		view.add_child(node)
	floor_node.mesh = quad
	panel.mesh = quad
	floor_node.transform = Transform3D(Basis(Vector3(0,0,2), Vector3(4.2,0,0), Vector3.UP), Vector3(-2.1,0,0.07))
	panel.transform = Transform3D(Basis.from_scale(Vector3(0.84,1.41,1)), Vector3(0,0,-0.76))
	floor_node.material_override = material(Color(0.64,0.67,0.71))
	panel.set_surface_override_material(0, material(Color(0.05,0.74,0.16) if green else Color(0.84,0.12,0.045)))
	world_env.environment = Environment.new()
	world_env.environment.background_mode = Environment.BG_COLOR
	world_env.environment.background_color = Color(0.9,0.95,1.0).linear_to_srgb()
	camera.fov = 42
	camera.look_at_from_position(Vector3(2.3,1.8,3.6), Vector3(0,0.55,-0.15))
	camera.make_current()

func records() -> Dictionary:
	var result := {
		5: [Producer.ENVIRONMENT, producer.rgb(world_env.environment.background_color.srgb_to_linear())],
		6: [Producer.CAMERA, producer.camera_bytes(view)],
	}
	for entry in [[floor_node, 3], [panel, 4]]:
		var node: MeshInstance3D = entry[0]
		if node.is_inside_tree():
			if node.mesh != quad:
				return {}
			result[1] = [Producer.MESH, geometry_bytes]
			result[entry[1]] = [Producer.INSTANCE, producer.instance_bytes(node, 1)]
	return result

func run() -> void:
	var args := OS.get_cmdline_user_args()
	if args.size() != 3 or args[0] not in ["a", "b"]:
		quit(1)
		return
	setup(args[0] == "b")
	geometry_bytes = producer.geometry(floor_node.mesh)
	# nc adapts Godot's duplex FileAccess to the private Unix stream on this host.
	var relay := OS.execute_with_pipe(args[2], ["-U", args[1]])
	if relay.is_empty() or not producer.begin(relay.stdio):
		quit(1)
		return
	for step in range(1, 7):
		if args[0] == "a":
			match step:
				2: camera.look_at_from_position(Vector3(-1.78,1.54,3.49), Vector3(0.15,0.55,-0.18))
				3: panel.position.x += 0.75
				4: panel.material_override = material(Color(0.05,0.74,0.16))
				5: view.remove_child(panel)
				6: view.remove_child(floor_node)
		var scene := records()
		if scene.is_empty() or not producer.publish(scene):
			printerr("Failed retained fixture commit ", step)
			quit(1)
			return
		# The supervisor advances both games together after both workers ACK.
		print("FRAME ", step)
		if OS.read_buffer_from_stdin(1) != PackedByteArray([1]):
			quit(1)
			return
	producer.packet(2, 2, PackedByteArray())
	if not producer.response_header(2, 0):
		quit(1)
		return
	for node in [floor_node, panel]:
		node.mesh = null
		node.free()
	quit()
