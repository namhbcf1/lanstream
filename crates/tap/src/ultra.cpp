// GPU decoder surface -> video processor -> 1080p NV12 staging.
// No CPU copy of the QHD decoder texture. The virtual camera still needs host memory.
#define NOMINMAX
#include <d3d11.h>
#include <d3d10.h>
#include <wrl/client.h>
using Microsoft::WRL::ComPtr;
namespace {
struct Processor {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11VideoDevice> vd;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11VideoContext> vc;
    ComPtr<ID3D11VideoProcessorEnumerator> enumerator;
    ComPtr<ID3D11VideoProcessor> processor;
    ComPtr<ID3D11Texture2D> target, staging;
    ComPtr<ID3D11VideoProcessorOutputView> output;
    bool init(ID3D11Device* dev) {
        device = dev;
        dev->GetImmediateContext(&context);
        if (!context || FAILED(device.As(&vd)) || FAILED(context.As(&vc))) return false;
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC d{};
        d.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        d.InputFrameRate = d.OutputFrameRate = {60,1};
        d.InputWidth=2560; d.InputHeight=1440; d.OutputWidth=1920; d.OutputHeight=1080;
        d.Usage=D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
        if (FAILED(vd->CreateVideoProcessorEnumerator(&d,&enumerator)) ||
            FAILED(vd->CreateVideoProcessor(enumerator.Get(),0,&processor))) return false;
        D3D11_TEXTURE2D_DESC t{};
        t.Width=1920; t.Height=1080; t.ArraySize=t.MipLevels=t.SampleDesc.Count=1;
        t.Format=DXGI_FORMAT_NV12; t.BindFlags=D3D11_BIND_RENDER_TARGET;
        if (FAILED(dev->CreateTexture2D(&t,nullptr,&target))) return false;
        t.Usage=D3D11_USAGE_STAGING; t.BindFlags=0; t.CPUAccessFlags=D3D11_CPU_ACCESS_READ;
        if (FAILED(dev->CreateTexture2D(&t,nullptr,&staging))) return false;
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC o{};
        o.ViewDimension=D3D11_VPOV_DIMENSION_TEXTURE2D;
        if (FAILED(vd->CreateVideoProcessorOutputView(target.Get(),enumerator.Get(),&o,&output))) return false;
        RECT src{0,0,2560,1440}, dst{0,0,1920,1080};
        vc->VideoProcessorSetStreamSourceRect(processor.Get(),0,TRUE,&src);
        vc->VideoProcessorSetStreamDestRect(processor.Get(),0,TRUE,&dst);
        vc->VideoProcessorSetStreamAutoProcessingMode(processor.Get(),0,FALSE);
        vc->VideoProcessorSetStreamFrameFormat(processor.Get(),0,D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        return true;
    }
};
struct Lock {
    ID3D10Multithread* mt;
    explicit Lock(ID3D10Multithread* x):mt(x){mt->Enter();}
    ~Lock(){mt->Leave();}
};
}
extern "C" int ultra_gpu(ID3D11Texture2D* texture, size_t slice, void* user,
                         int (*publish)(void*,const unsigned char*,unsigned)) {
    if (!texture) return 0;
    D3D11_TEXTURE2D_DESC desc{};
    texture->GetDesc(&desc);
    if (desc.Format!=DXGI_FORMAT_NV12 || slice>=desc.ArraySize ||
        desc.Width<2560 || desc.Height<1440) return -2;
    ComPtr<ID3D11Device> dev;
    texture->GetDevice(&dev);
    ComPtr<ID3D10Multithread> mt;
    if (!dev || FAILED(dev.As(&mt))) return -3;
    if (!mt->GetMultithreadProtected()) {
        if (dev->GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED) return -4;
        mt->SetMultithreadProtected(TRUE);
        if (!mt->GetMultithreadProtected()) return -5;
    }
    Lock lock(mt.Get());
    static Processor p;
    if (p.device.Get()!=dev.Get()) {
        p=Processor{};
        if (!p.init(dev.Get())) {p=Processor{};return -6;}
    }
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC in{};
    in.ViewDimension=D3D11_VPIV_DIMENSION_TEXTURE2D;
    in.Texture2D.ArraySlice=static_cast<UINT>(slice);
    ComPtr<ID3D11VideoProcessorInputView> view;
    if (FAILED(p.vd->CreateVideoProcessorInputView(texture,p.enumerator.Get(),&in,&view))) return -7;
    D3D11_VIDEO_PROCESSOR_STREAM stream{};
    stream.Enable=TRUE; stream.pInputSurface=view.Get();
    if (FAILED(p.vc->VideoProcessorBlt(p.processor.Get(),p.output.Get(),0,1,&stream))) return -8;
    p.context->CopyResource(p.staging.Get(),p.target.Get());
    D3D11_MAPPED_SUBRESOURCE frame{};
    if (FAILED(p.context->Map(p.staging.Get(),0,D3D11_MAP_READ,0,&frame))) return -9;
    int result=publish(user,static_cast<const unsigned char*>(frame.pData),frame.RowPitch);
    p.context->Unmap(p.staging.Get(),0);
    return result;
}
