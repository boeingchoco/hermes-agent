// Compiles GPUI's HLSL entry points with D3DCompile, the same compiler fxc.exe wraps.
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
typedef struct Blob Blob;
typedef struct { HRESULT (WINAPI*QI)(Blob*,const void*,void**); ULONG (WINAPI*AddRef)(Blob*); ULONG (WINAPI*Release)(Blob*); void* (WINAPI*Ptr)(Blob*); SIZE_T (WINAPI*Size)(Blob*);} BlobVt;
struct Blob { BlobVt *v; };
typedef HRESULT (WINAPI *Compile)(const void*,SIZE_T,const char*,const void*,void*,const char*,const char*,UINT,UINT,Blob**,Blob**);
int main(int c,char**a){
  if(c<5){fprintf(stderr,"usage: shaderc dll hlsl outdir module...\n");return 2;}
  HMODULE m=LoadLibraryA(a[1]); if(!m){fprintf(stderr,"load %s: %lu\n",a[1],GetLastError());return 1;}
  Compile f=(Compile)(void*)GetProcAddress(m,"D3DCompile");
  FILE*h=fopen(a[2],"rb"); if(!h)return 1; fseek(h,0,SEEK_END); long n=ftell(h); rewind(h); char*s=malloc(n); fread(s,1,n,h); fclose(h);
  for(int i=4;i<c;i++) for(int k=0;k<2;k++){
    char e[128],o[512]; snprintf(e,128,"%s_%s",a[i],k?"fragment":"vertex"); snprintf(o,512,"%s/%s_%s.cso",a[3],a[i],k?"ps":"vs");
    Blob*b=0,*err=0; HRESULT r=f(s,n,"shaders.hlsl",0,(void*)1,e,k?"ps_4_1":"vs_4_1",1<<15,0,&b,&err); // D3DCOMPILE_OPTIMIZATION_LEVEL3 = 1<<15
    if(err) fprintf(stderr,"%s: %.*s\n",e,(int)err->v->Size(err),(char*)err->v->Ptr(err));
    if(r<0){fprintf(stderr,"%s failed %lx\n",e,r);return 1;}
    FILE*w=fopen(o,"wb"); fwrite(b->v->Ptr(b),1,b->v->Size(b),w); fclose(w); printf("%s %u\n",o,(unsigned)b->v->Size(b));
  } return 0; }
