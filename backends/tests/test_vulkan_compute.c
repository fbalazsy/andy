// SPDX-License-Identifier: MIT
// Real Vulkan compute shader E2E verification client exercising Mesa `libvulkan_virtio.so`
// (`VN_DEBUG=vtest`, `VTEST_SOCKET_NAME=...`) -> `andy-universal venus-gate` ->
// `virglrenderer --venus` -> hardware GPU (`buf[i] = i * 3 + 7` for 4096 elements).

#include <vulkan/vulkan.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define ELEMENT_COUNT 4096u
#define WORKGROUP_SIZE 64u

#define VK_CHECK(expr)                                                                 \
    do {                                                                               \
        VkResult _r = (expr);                                                          \
        if (_r != VK_SUCCESS) {                                                        \
            fprintf(stderr, "VK_CHECK failed at %s:%d: %s = %d\n", __FILE__, __LINE__, \
                    #expr, (int)_r);                                                   \
            return 1;                                                                  \
        }                                                                              \
    } while (0)

static uint32_t find_host_coherent_memory(
    const VkPhysicalDeviceMemoryProperties *props,
    uint32_t type_bits)
{
    const VkMemoryPropertyFlags want =
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
    for (uint32_t i = 0; i < props->memoryTypeCount; ++i) {
        if ((type_bits & (1u << i)) &&
            (props->memoryTypes[i].propertyFlags & want) == want) {
            return i;
        }
    }
    fprintf(stderr, "No HOST_VISIBLE|HOST_COHERENT Vulkan memory type found\n");
    exit(1);
}

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "Usage: %s <compute_mul_add.spv>\n", argv[0]);
        return 2;
    }

    FILE *f = fopen(argv[1], "rb");
    if (!f) {
        perror("fopen spv");
        return 1;
    }
    fseek(f, 0, SEEK_END);
    long spv_size = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (spv_size <= 0 || (spv_size % 4) != 0) {
        fprintf(stderr, "Invalid SPIR-V size: %ld\n", spv_size);
        fclose(f);
        return 1;
    }
    uint32_t *spv_code = (uint32_t *)malloc((size_t)spv_size);
    if (!spv_code || fread(spv_code, 1, (size_t)spv_size, f) != (size_t)spv_size) {
        fprintf(stderr, "Failed reading SPIR-V binary\n");
        fclose(f);
        free(spv_code);
        return 1;
    }
    fclose(f);

    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "andy-venus-compute-e2e",
        .applicationVersion = VK_MAKE_VERSION(1, 0, 0),
        .apiVersion = VK_API_VERSION_1_1,
    };
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
    };
    VkInstance instance = VK_NULL_HANDLE;
    VK_CHECK(vkCreateInstance(&ici, NULL, &instance));

    uint32_t gpu_count = 0;
    VK_CHECK(vkEnumeratePhysicalDevices(instance, &gpu_count, NULL));
    if (gpu_count == 0) {
        fprintf(stderr, "Zero Vulkan physical devices enumerated via Venus!\n");
        return 1;
    }
    VkPhysicalDevice *gpus = (VkPhysicalDevice *)calloc(gpu_count, sizeof(VkPhysicalDevice));
    VK_CHECK(vkEnumeratePhysicalDevices(instance, &gpu_count, gpus));
    VkPhysicalDevice phys = gpus[0];
    free(gpus);

    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(phys, &props);
    printf("[VENUS-GPU] PhysicalDevice: %s (vendor=0x%x device=0x%x api=%u.%u.%u)\n",
           props.deviceName, props.vendorID, props.deviceID,
           VK_API_VERSION_MAJOR(props.apiVersion),
           VK_API_VERSION_MINOR(props.apiVersion),
           VK_API_VERSION_PATCH(props.apiVersion));
    if (strstr(props.deviceName, "Venus") == NULL) {
        fprintf(stderr, "Expected Virtio-GPU Venus physical device, got: %s\n", props.deviceName);
        return 1;
    }

    uint32_t qf_count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(phys, &qf_count, NULL);
    VkQueueFamilyProperties *qfs =
        (VkQueueFamilyProperties *)calloc(qf_count, sizeof(VkQueueFamilyProperties));
    vkGetPhysicalDeviceQueueFamilyProperties(phys, &qf_count, qfs);
    uint32_t compute_qf = UINT32_MAX;
    for (uint32_t i = 0; i < qf_count; ++i) {
        if (qfs[i].queueFlags & VK_QUEUE_COMPUTE_BIT) {
            compute_qf = i;
            break;
        }
    }
    free(qfs);
    if (compute_qf == UINT32_MAX) {
        fprintf(stderr, "No VK_QUEUE_COMPUTE_BIT queue family found\n");
        return 1;
    }

    float qprio = 1.0f;
    VkDeviceQueueCreateInfo qci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = compute_qf,
        .queueCount = 1,
        .pQueuePriorities = &qprio,
    };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci,
    };
    VkDevice dev = VK_NULL_HANDLE;
    VK_CHECK(vkCreateDevice(phys, &dci, NULL, &dev));

    VkQueue queue = VK_NULL_HANDLE;
    vkGetDeviceQueue(dev, compute_qf, 0, &queue);

    VkDeviceSize byte_size = (VkDeviceSize)ELEMENT_COUNT * sizeof(uint32_t);
    VkBufferCreateInfo bci = {
        .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
        .size = byte_size,
        .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    VkBuffer buffer = VK_NULL_HANDLE;
    VK_CHECK(vkCreateBuffer(dev, &bci, NULL, &buffer));

    VkMemoryRequirements mem_reqs;
    vkGetBufferMemoryRequirements(dev, buffer, &mem_reqs);
    VkPhysicalDeviceMemoryProperties mem_props;
    vkGetPhysicalDeviceMemoryProperties(phys, &mem_props);
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = mem_reqs.size,
        .memoryTypeIndex = find_host_coherent_memory(&mem_props, mem_reqs.memoryTypeBits),
    };
    VkDeviceMemory mem = VK_NULL_HANDLE;
    VK_CHECK(vkAllocateMemory(dev, &mai, NULL, &mem));
    VK_CHECK(vkBindBufferMemory(dev, buffer, mem, 0));

    uint32_t *mapped = NULL;
    VK_CHECK(vkMapMemory(dev, mem, 0, byte_size, 0, (void **)&mapped));
    for (uint32_t i = 0; i < ELEMENT_COUNT; ++i) {
        mapped[i] = i;
    }
    vkUnmapMemory(dev, mem);

    VkShaderModuleCreateInfo smci = {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = (size_t)spv_size,
        .pCode = spv_code,
    };
    VkShaderModule shader = VK_NULL_HANDLE;
    VK_CHECK(vkCreateShaderModule(dev, &smci, NULL, &shader));
    free(spv_code);

    VkDescriptorSetLayoutBinding binding = {
        .binding = 0,
        .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
        .descriptorCount = 1,
        .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT,
    };
    VkDescriptorSetLayoutCreateInfo dslci = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 1,
        .pBindings = &binding,
    };
    VkDescriptorSetLayout dsl = VK_NULL_HANDLE;
    VK_CHECK(vkCreateDescriptorSetLayout(dev, &dslci, NULL, &dsl));

    VkPipelineLayoutCreateInfo plci = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1,
        .pSetLayouts = &dsl,
    };
    VkPipelineLayout pl = VK_NULL_HANDLE;
    VK_CHECK(vkCreatePipelineLayout(dev, &plci, NULL, &pl));

    VkComputePipelineCreateInfo cpci = {
        .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .stage = {
            .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
            .stage = VK_SHADER_STAGE_COMPUTE_BIT,
            .module = shader,
            .pName = "main",
        },
        .layout = pl,
    };
    VkPipeline pipeline = VK_NULL_HANDLE;
    VK_CHECK(vkCreateComputePipelines(dev, VK_NULL_HANDLE, 1, &cpci, NULL, &pipeline));

    VkDescriptorPoolSize pool_size = {
        .type = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
        .descriptorCount = 1,
    };
    VkDescriptorPoolCreateInfo dpci = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        .maxSets = 1,
        .poolSizeCount = 1,
        .pPoolSizes = &pool_size,
    };
    VkDescriptorPool dpool = VK_NULL_HANDLE;
    VK_CHECK(vkCreateDescriptorPool(dev, &dpci, NULL, &dpool));

    VkDescriptorSetAllocateInfo dsai = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = dpool,
        .descriptorSetCount = 1,
        .pSetLayouts = &dsl,
    };
    VkDescriptorSet dset = VK_NULL_HANDLE;
    VK_CHECK(vkAllocateDescriptorSets(dev, &dsai, &dset));

    VkDescriptorBufferInfo dbi = {
        .buffer = buffer,
        .offset = 0,
        .range = byte_size,
    };
    VkWriteDescriptorSet wds = {
        .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
        .dstSet = dset,
        .dstBinding = 0,
        .descriptorCount = 1,
        .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
        .pBufferInfo = &dbi,
    };
    vkUpdateDescriptorSets(dev, 1, &wds, 0, NULL);

    VkCommandPoolCreateInfo cmpci = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .queueFamilyIndex = compute_qf,
    };
    VkCommandPool cmd_pool = VK_NULL_HANDLE;
    VK_CHECK(vkCreateCommandPool(dev, &cmpci, NULL, &cmd_pool));

    VkCommandBufferAllocateInfo cbai = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = cmd_pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = 1,
    };
    VkCommandBuffer cmd = VK_NULL_HANDLE;
    VK_CHECK(vkAllocateCommandBuffers(dev, &cbai, &cmd));

    VkCommandBufferBeginInfo cbbi = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    };
    VK_CHECK(vkBeginCommandBuffer(cmd, &cbbi));
    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
    vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pl, 0, 1, &dset, 0, NULL);
    vkCmdDispatch(cmd, ELEMENT_COUNT / WORKGROUP_SIZE, 1, 1);
    VK_CHECK(vkEndCommandBuffer(cmd));

    VkFenceCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    VkFence fence = VK_NULL_HANDLE;
    VK_CHECK(vkCreateFence(dev, &fci, NULL, &fence));

    VkSubmitInfo si = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 1,
        .pCommandBuffers = &cmd,
    };
    VK_CHECK(vkQueueSubmit(queue, 1, &si, fence));
    VK_CHECK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 5000000000ULL));

    VK_CHECK(vkMapMemory(dev, mem, 0, byte_size, 0, (void **)&mapped));
    for (uint32_t i = 0; i < ELEMENT_COUNT; ++i) {
        uint32_t expected = i * 3u + 7u;
        if (mapped[i] != expected) {
            fprintf(stderr, "GPU compute mismatch at [%u]: got %u, expected %u\n",
                    i, mapped[i], expected);
            return 1;
        }
    }
    vkUnmapMemory(dev, mem);
    printf("[VENUS-GPU] PASS: 4096/4096 elements computed accurately on hardware GPU via Venus!\n");

    vkDestroyFence(dev, fence, NULL);
    vkDestroyCommandPool(dev, cmd_pool, NULL);
    vkDestroyDescriptorPool(dev, dpool, NULL);
    vkDestroyPipeline(dev, pipeline, NULL);
    vkDestroyPipelineLayout(dev, pl, NULL);
    vkDestroyDescriptorSetLayout(dev, dsl, NULL);
    vkDestroyShaderModule(dev, shader, NULL);
    vkDestroyBuffer(dev, buffer, NULL);
    vkFreeMemory(dev, mem, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(instance, NULL);
    return 0;
}
