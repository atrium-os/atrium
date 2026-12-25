/* Headless triangle for capturing RADV's command stream (RADV_DEBUG=dumpibs)
 * under the amdgpu noop drm-shim. Bring-up tool, not shipped. */
#include <vulkan/vulkan.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CK(x) do { VkResult r_ = (x); if (r_ != VK_SUCCESS) { \
	fprintf(stderr, "%s: %d\n", #x, r_); exit(1); } } while (0)

static void *
slurp(const char *p, size_t *n)
{
	FILE *f = fopen(p, "rb");
	void *b;

	if (f == NULL) { perror(p); exit(1); }
	fseek(f, 0, SEEK_END); *n = ftell(f); fseek(f, 0, SEEK_SET);
	b = malloc(*n);
	if (fread(b, 1, *n, f) != *n) exit(1);
	fclose(f);
	return (b);
}

static VkShaderModule
mod(VkDevice d, const char *p)
{
	size_t n;
	void *b = slurp(p, &n);
	VkShaderModuleCreateInfo ci = { VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
	    NULL, 0, n, b };
	VkShaderModule m;

	CK(vkCreateShaderModule(d, &ci, NULL, &m));
	return (m);
}

int
main(int argc, char **argv)
{
	const char *vs = argc > 2 ? argv[1] : "tri.vert.spv";
	const char *fs = argc > 2 ? argv[2] : "tri.frag.spv";
	VkApplicationInfo ai = { VK_STRUCTURE_TYPE_APPLICATION_INFO, NULL, "tri",
	    1, NULL, 0, VK_API_VERSION_1_3 };
	VkInstanceCreateInfo ici = { VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, NULL,
	    0, &ai };
	VkInstance in;
	VkPhysicalDevice pd[4];
	uint32_t npd = 4;
	VkPhysicalDeviceProperties pp;
	float prio = 1;
	VkDeviceQueueCreateInfo qci = { VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
	    NULL, 0, 0, 1, &prio };
	VkPhysicalDeviceVulkan13Features f13 = {
	    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES };
	VkDeviceCreateInfo dci = { VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, &f13, 0,
	    1, &qci };
	VkDevice d;
	VkQueue q;

	CK(vkCreateInstance(&ici, NULL, &in));
	CK(vkEnumeratePhysicalDevices(in, &npd, pd));
	vkGetPhysicalDeviceProperties(pd[0], &pp);
	fprintf(stderr, "device: %s\n", pp.deviceName);
	f13.dynamicRendering = VK_TRUE;
	CK(vkCreateDevice(pd[0], &dci, NULL, &d));
	vkGetDeviceQueue(d, 0, 0, &q);

	/* 64x64 RGBA8 linear colour target. */
	VkImageCreateInfo ii = { VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, NULL, 0,
	    VK_IMAGE_TYPE_2D, VK_FORMAT_R8G8B8A8_UNORM, { 64, 64, 1 }, 1, 1,
	    VK_SAMPLE_COUNT_1_BIT, VK_IMAGE_TILING_LINEAR,
	    VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT, VK_SHARING_MODE_EXCLUSIVE, 0,
	    NULL, VK_IMAGE_LAYOUT_UNDEFINED };
	VkImage img;
	VkMemoryRequirements mr;
	VkDeviceMemory mem;

	CK(vkCreateImage(d, &ii, NULL, &img));
	vkGetImageMemoryRequirements(d, img, &mr);
	VkPhysicalDeviceMemoryProperties mp;
	uint32_t mt = 0;
	vkGetPhysicalDeviceMemoryProperties(pd[0], &mp);
	for (uint32_t i = 0; i < mp.memoryTypeCount; i++)
		if ((mr.memoryTypeBits & (1u << i)) && (mp.memoryTypes[i].propertyFlags &
		    VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT)) { mt = i; break; }
	VkMemoryAllocateInfo mai = { VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, NULL,
	    mr.size, mt };
	CK(vkAllocateMemory(d, &mai, NULL, &mem));
	CK(vkBindImageMemory(d, img, mem, 0));
	VkImageViewCreateInfo vci = { VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
	    NULL, 0, img, VK_IMAGE_VIEW_TYPE_2D, VK_FORMAT_R8G8B8A8_UNORM, { 0 },
	    { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
	VkImageView iv;
	CK(vkCreateImageView(d, &vci, NULL, &iv));

	/* D32 depth, sampled later as a shadow map would be. */
	VkImageCreateInfo di = ii;
	di.format = VK_FORMAT_D32_SFLOAT;
	di.tiling = VK_IMAGE_TILING_OPTIMAL;
	di.usage = VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
	VkImage dimg;
	VkDeviceMemory dmem;
	CK(vkCreateImage(d, &di, NULL, &dimg));
	vkGetImageMemoryRequirements(d, dimg, &mr);
	fprintf(stderr, "depth size %llu align %llu\n", (unsigned long long)mr.size, (unsigned long long)mr.alignment);
	mai.allocationSize = mr.size;
	for (uint32_t i = 0; i < mp.memoryTypeCount; i++)
		if (mr.memoryTypeBits & (1u << i)) { mai.memoryTypeIndex = i; break; }
	CK(vkAllocateMemory(d, &mai, NULL, &dmem));
	CK(vkBindImageMemory(d, dimg, dmem, 0));
	VkImageViewCreateInfo dvci = vci;
	dvci.image = dimg;
	dvci.format = VK_FORMAT_D32_SFLOAT;
	dvci.subresourceRange.aspectMask = VK_IMAGE_ASPECT_DEPTH_BIT;
	VkImageView dv;
	CK(vkCreateImageView(d, &dvci, NULL, &dv));

	/* Pipeline: no vertex input, triangle list, no cull, no depth. */
	VkPipelineLayoutCreateInfo plci = {
	    VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO };
	VkPipelineLayout pl;
	CK(vkCreatePipelineLayout(d, &plci, NULL, &pl));
	VkPipelineShaderStageCreateInfo st[2] = {
	    { VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, NULL, 0,
	      VK_SHADER_STAGE_VERTEX_BIT, mod(d, vs), "main" },
	    { VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, NULL, 0,
	      VK_SHADER_STAGE_FRAGMENT_BIT, mod(d, fs), "main" } };
	VkPipelineVertexInputStateCreateInfo vi = {
	    VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO };
	VkPipelineInputAssemblyStateCreateInfo ia = {
	    VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO, NULL, 0,
	    VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST };
	VkViewport vp = { 0, 0, 64, 64, 0, 1 };
	VkRect2D sc = { { 0, 0 }, { 64, 64 } };
	VkPipelineViewportStateCreateInfo vps = {
	    VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO, NULL, 0, 1, &vp,
	    1, &sc };
	VkPipelineRasterizationStateCreateInfo rs = {
	    VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO, NULL, 0, 0,
	    0, VK_POLYGON_MODE_FILL, VK_CULL_MODE_NONE,
	    VK_FRONT_FACE_COUNTER_CLOCKWISE, 0, 0, 0, 0, 1 };
	VkPipelineMultisampleStateCreateInfo ms = {
	    VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO, NULL, 0,
	    VK_SAMPLE_COUNT_1_BIT };
	VkPipelineColorBlendAttachmentState cba = { 0 };
	cba.colorWriteMask = 0xf;
	VkPipelineColorBlendStateCreateInfo cb = {
	    VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO, NULL, 0, 0,
	    0, 1, &cba };
	VkFormat cf = VK_FORMAT_R8G8B8A8_UNORM;
	VkPipelineRenderingCreateInfo pri = {
	    VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO, NULL, 0, 1, &cf,
	    VK_FORMAT_D32_SFLOAT };
	VkPipelineDepthStencilStateCreateInfo ds = {
	    VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO };
	ds.depthTestEnable = 1;
	ds.depthWriteEnable = 1;
	ds.depthCompareOp = VK_COMPARE_OP_LESS;
	VkGraphicsPipelineCreateInfo gpci = {
	    VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO, &pri, 0, 2, st, &vi,
	    &ia, NULL, &vps, &rs, &ms, &ds, &cb, NULL, pl };
	VkPipeline pipe;
	CK(vkCreateGraphicsPipelines(d, VK_NULL_HANDLE, 1, &gpci, NULL, &pipe));

	VkCommandPoolCreateInfo cpci = { VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
	    NULL, 0, 0 };
	VkCommandPool cp;
	CK(vkCreateCommandPool(d, &cpci, NULL, &cp));
	VkCommandBufferAllocateInfo cbai = {
	    VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, NULL, cp,
	    VK_COMMAND_BUFFER_LEVEL_PRIMARY, 1 };
	VkCommandBuffer c;
	CK(vkAllocateCommandBuffers(d, &cbai, &c));
	VkCommandBufferBeginInfo bi = { VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO };
	CK(vkBeginCommandBuffer(c, &bi));
	VkImageMemoryBarrier b = { VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, NULL, 0,
	    VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT, VK_IMAGE_LAYOUT_UNDEFINED,
	    VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, 0, 0, img,
	    { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
	vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
	    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0, 0, NULL, 0, NULL, 1,
	    &b);
	VkRenderingAttachmentInfo ca = { VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
	    NULL, iv, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL };
	ca.loadOp = VK_ATTACHMENT_LOAD_OP_LOAD;
	ca.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
	VkRenderingAttachmentInfo da = { VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
	    NULL, dv, VK_IMAGE_LAYOUT_DEPTH_ATTACHMENT_OPTIMAL };
	da.loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR;
	da.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
	da.clearValue.depthStencil.depth = 1.0f;
	VkImageMemoryBarrier db = b;
	db.image = dimg;
	db.dstAccessMask = VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT;
	db.newLayout = VK_IMAGE_LAYOUT_DEPTH_ATTACHMENT_OPTIMAL;
	db.subresourceRange.aspectMask = VK_IMAGE_ASPECT_DEPTH_BIT;
	vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
	    VK_PIPELINE_STAGE_EARLY_FRAGMENT_TESTS_BIT, 0, 0, NULL, 0, NULL, 1, &db);
	VkRenderingInfo ri = { VK_STRUCTURE_TYPE_RENDERING_INFO, NULL, 0, sc, 1, 0,
	    1, &ca, &da };
	vkCmdBeginRendering(c, &ri);
	vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_GRAPHICS, pipe);
	vkCmdDraw(c, 3, 1, 0, 0);
	vkCmdEndRendering(c);
	CK(vkEndCommandBuffer(c));
	VkSubmitInfo si = { VK_STRUCTURE_TYPE_SUBMIT_INFO, NULL, 0, NULL, NULL, 1,
	    &c };
	CK(vkQueueSubmit(q, 1, &si, VK_NULL_HANDLE));
	CK(vkQueueWaitIdle(q));
	fprintf(stderr, "submitted\n");
	return (0);
}
